mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use chrono::{Duration, Utc};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tower::ServiceExt;

use rust_s3_navigator::config::{CliArgs, load_config_with_env};
use rust_s3_navigator::{AppState, build_app};

use common::{MockS3Mode, StatefulS3Store, build_test_app_with_toml, start_mock_s3};

async fn create_profile(app: &axum::Router, payload: Value) {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn test_single_bucket_fallback_without_list_buckets() {
    let mut store = StatefulS3Store {
        deny_list_buckets: true,
        ..Default::default()
    };
    store.put_object(
        "photos",
        "holiday.jpg",
        b"jpeg-bytes".to_vec(),
        "image/jpeg",
        Utc::now(),
    );
    let shared_store = Arc::new(Mutex::new(store));
    let mock = start_mock_s3(MockS3Mode::Stateful(shared_store)).await;

    let (_dir, _state, app) = build_test_app_with_toml(None);

    // 1. With default_bucket configured -> synthetic single-bucket fallback
    create_profile(
        &app,
        json!({
            "id": "scoped-user",
            "name": "Scoped User",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK_SCOPED",
            "secret_access_key": "SK_SCOPED",
            "force_path_style": true,
            "default_bucket": "photos"
        }),
    )
    .await;

    let bkt_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/scoped-user/buckets")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bkt_res.status(), StatusCode::OK);
    let bkt_json: Value =
        serde_json::from_slice(&to_bytes(bkt_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(bkt_json["list_buckets_denied"], true);
    assert_eq!(bkt_json["source"], "default_bucket_fallback");
    assert_eq!(bkt_json["buckets"][0]["name"], "photos");
    assert_eq!(bkt_json["buckets"][0]["access"], "direct_configured");

    // Verify object listing works inside that fallback bucket
    let list_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/scoped-user/buckets/photos/objects")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list_res.status(), StatusCode::OK);
    let list_json: Value =
        serde_json::from_slice(&to_bytes(list_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(list_json["items"][0]["key"], "holiday.jpg");

    // 2. Without default_bucket -> empty list with list_buckets_denied: true
    create_profile(
        &app,
        json!({
            "id": "no-default",
            "name": "No Default",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK_NO_DEF",
            "secret_access_key": "SK_NO_DEF",
            "force_path_style": true
        }),
    )
    .await;
    let empty_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/no-default/buckets")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(empty_res.status(), StatusCode::OK);
    let empty_json: Value =
        serde_json::from_slice(&to_bytes(empty_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(empty_json["list_buckets_denied"], true);
    assert_eq!(empty_json["source"], "denied");
    assert_eq!(empty_json["buckets"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn test_picasa_pagination_sorting_filtering() {
    let mut store = StatefulS3Store::default();
    let base_time = Utc::now();

    // 5 folders
    for folder in ["albums", "holiday-2025", "trips", "raw", "archive"] {
        store.put_object(
            "gallery",
            &format!("{folder}/seed.txt"),
            b"seed".to_vec(),
            "text/plain",
            base_time,
        );
    }

    // 60 images
    for i in 0..60 {
        let size = (i + 1) * 10;
        store.put_object(
            "gallery",
            &format!("img-{i:03}.jpg"),
            vec![b'a'; size],
            "image/jpeg",
            base_time - Duration::seconds(i as i64),
        );
    }

    // 35 videos (including 3 matching "holiday")
    for i in 0..35 {
        let name = if i < 3 {
            format!("holiday-clip-{i:02}.mp4")
        } else {
            format!("vid-{i:02}.mp4")
        };
        store.put_object(
            "gallery",
            &name,
            vec![b'v'; (i + 1) * 100],
            "video/mp4",
            base_time + Duration::seconds(i as i64),
        );
    }

    // 20 docs
    for i in 0..20 {
        store.put_object(
            "gallery",
            &format!("doc-{i:02}.pdf"),
            vec![b'd'; 50],
            "application/pdf",
            base_time,
        );
    }

    let mock = start_mock_s3(MockS3Mode::Stateful(Arc::new(Mutex::new(store)))).await;
    let (_dir, _state, app) = build_test_app_with_toml(None);
    create_profile(
        &app,
        json!({
            "id": "picasa",
            "name": "Picasa",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK",
            "secret_access_key": "SK",
            "force_path_style": true
        }),
    )
    .await;

    // 1. Page 1, per_page=24 -> 5 folders first, then 19 objects, exact counts (120 total -> 5 pages)
    let p1_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/picasa/buckets/gallery/objects?page=1&per_page=24")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p1_res.status(), StatusCode::OK);
    let p1: Value =
        serde_json::from_slice(&to_bytes(p1_res.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(p1["pagination"]["mode"], "indexed");
    assert_eq!(p1["pagination"]["truncated"], false);
    assert_eq!(p1["pagination"]["total_items"], 120);
    assert_eq!(p1["pagination"]["total_folders"], 5);
    assert_eq!(p1["pagination"]["total_objects"], 115);
    assert_eq!(p1["pagination"]["total_pages"], 5);
    assert_eq!(p1["pagination"]["has_prev"], false);
    assert_eq!(p1["pagination"]["has_next"], true);
    let p1_items = p1["items"].as_array().unwrap();
    assert_eq!(p1_items.len(), 24);
    for folder_item in &p1_items[..5] {
        assert_eq!(folder_item["kind"], "folder");
    }
    assert_eq!(p1_items[5]["kind"], "object");
    assert!(p1["effective_permissions"]["capabilities"].is_object());

    // 2. Page 2, sort=size&order=desc -> largest videos first on page 1, descending sizes on page 2
    let p2_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/picasa/buckets/gallery/objects?page=2&per_page=24&sort=size&order=desc")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let p2: Value =
        serde_json::from_slice(&to_bytes(p2_res.into_body(), 256 * 1024).await.unwrap()).unwrap();
    let p2_items = p2["items"].as_array().unwrap();
    assert_eq!(p2_items.len(), 24);
    assert_eq!(p2["pagination"]["has_prev"], true);
    let sizes: Vec<u64> = p2_items
        .iter()
        .map(|i| i["size"].as_u64().unwrap())
        .collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]));

    // 3. media_type=video & search=holiday (and include_folders=false)
    let vid_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/picasa/buckets/gallery/objects?media_type=video&search=holiday&include_folders=false")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let vid: Value =
        serde_json::from_slice(&to_bytes(vid_res.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(vid["pagination"]["total_items"], 3);
    assert_eq!(vid["items"].as_array().unwrap().len(), 3);
    assert!(
        vid["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["media_kind"] == "video" && i["name"].as_str().unwrap().contains("holiday"))
    );

    // 4. Picasa ellipsis window on 12 pages (per_page=10, page=6 -> [1, null, 4, 5, 6, 7, 8, null, 12])
    let ell_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/picasa/buckets/gallery/objects?page=6&per_page=10")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ell: Value =
        serde_json::from_slice(&to_bytes(ell_res.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(
        ell["pagination"]["pages"],
        json!([1, null, 4, 5, 6, 7, 8, null, 12])
    );
}

#[tokio::test]
async fn test_hybrid_bookmark_fallback_above_threshold() {
    let mut store = StatefulS3Store::default();
    let now = Utc::now();
    for i in 0..130 {
        store.put_object(
            "huge",
            &format!("file-{i:03}.jpg"),
            b"x".to_vec(),
            "image/jpeg",
            now,
        );
    }
    let mock = start_mock_s3(MockS3Mode::Stateful(Arc::new(Mutex::new(store)))).await;

    let dir = TempDir::new().unwrap();
    let cli = CliArgs {
        config: Some(dir.path().join("config.toml")),
        cache_dir: Some(dir.path().join("cache")),
        index_max_entries: Some(100), // minimum allowed threshold
        ..Default::default()
    };
    let loaded = load_config_with_env(&cli, &HashMap::new()).unwrap();
    let app = build_app(AppState::from_loaded(loaded));

    create_profile(
        &app,
        json!({
            "id": "bm-prof",
            "name": "Bookmark Test",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK",
            "secret_access_key": "SK",
            "force_path_style": true
        }),
    )
    .await;

    // Page 1 -> transitions to bookmarked mode cleanly
    let res1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/bm-prof/buckets/huge/objects?page=1&per_page=30")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res1.status(), StatusCode::OK);
    let j1: Value =
        serde_json::from_slice(&to_bytes(res1.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(j1["pagination"]["mode"], "bookmarked");
    assert_eq!(j1["pagination"]["truncated"], true);
    assert_eq!(j1["pagination"]["has_prev"], false);
    assert_eq!(j1["pagination"]["has_next"], true);
    assert_eq!(j1["items"].as_array().unwrap().len(), 30);

    // Jump to Page 3 -> steps via ContinuationToken bookmarks cleanly
    let res3 = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/bm-prof/buckets/huge/objects?page=3&per_page=30")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res3.status(), StatusCode::OK);
    let j3: Value =
        serde_json::from_slice(&to_bytes(res3.into_body(), 256 * 1024).await.unwrap()).unwrap();
    assert_eq!(j3["pagination"]["mode"], "bookmarked");
    assert_eq!(j3["pagination"]["page"], 3);
    assert_eq!(j3["pagination"]["has_prev"], true);
    assert_eq!(j3["items"].as_array().unwrap().len(), 30);
    assert_eq!(j3["items"][0]["key"], "file-060.jpg");
}

#[tokio::test]
async fn test_special_character_keys_preserved() {
    let mut store = StatefulS3Store::default();
    store
        .buckets
        .insert("special".to_string(), Default::default());
    let mock = start_mock_s3(MockS3Mode::Stateful(Arc::new(Mutex::new(store)))).await;
    let (_dir, _state, app) = build_test_app_with_toml(None);

    create_profile(
        &app,
        json!({
            "id": "special-prof",
            "name": "Special Keys",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK",
            "secret_access_key": "SK",
            "force_path_style": true
        }),
    )
    .await;

    let tricky_key = "folder//double slash/café-日本語 #1 %20.jpg";
    let encoded_key: String = url::form_urlencoded::byte_serialize(tricky_key.as_bytes()).collect();
    let payload = b"0123456789ABCDEF".to_vec();

    // 1. Upload via ?key=...
    let put_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/profiles/special-prof/buckets/special/object?key={encoded_key}"
                ))
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header("x-s3nav-meta-author", "marcos")
                .body(Body::from(payload.clone()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_res.status(), StatusCode::OK);
    let put_json: Value =
        serde_json::from_slice(&to_bytes(put_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(put_json["key"], tricky_key);

    // 2. Metadata inspection preserves exact key and custom user metadata
    let meta_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/profiles/special-prof/buckets/special/object/metadata?key={encoded_key}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(meta_res.status(), StatusCode::OK);
    let meta_json: Value =
        serde_json::from_slice(&to_bytes(meta_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(meta_json["key"], tricky_key);
    assert_eq!(meta_json["size"], 16);
    assert_eq!(meta_json["media_kind"], "image");
    assert_eq!(meta_json["user_metadata"]["author"], "marcos");

    // 3. Ranged download (bytes=4-7) & RFC 5987 Content-Disposition
    let dl_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/profiles/special-prof/buckets/special/object/download?key={encoded_key}"
                ))
                .header(header::RANGE, "bytes=4-7")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(dl_res.status(), StatusCode::PARTIAL_CONTENT);
    let disp = dl_res
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(disp.contains("attachment;"));
    assert!(disp.contains("filename*=UTF-8''"));
    let dl_bytes = to_bytes(dl_res.into_body(), 65536).await.unwrap();
    assert_eq!(&dl_bytes[..], b"4567");

    // 4. Copy tricky key to another tricky key
    let dest_key = "copied//target #2 %20 café.jpg";
    let copy_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/special-prof/buckets/special/objects/copy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "source_key": tricky_key,
                        "destination_key": dest_key
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let copy_status = copy_res.status();
    let copy_body =
        String::from_utf8_lossy(&to_bytes(copy_res.into_body(), 65536).await.unwrap()).into_owned();
    assert_eq!(copy_status, StatusCode::OK, "copy_body={copy_body}");

    // 5. Delete original tricky key and verify 404 on metadata
    let del_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!(
                    "/api/v1/profiles/special-prof/buckets/special/object?key={encoded_key}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_res.status(), StatusCode::NO_CONTENT);

    let gone_res = app
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/profiles/special-prof/buckets/special/object/metadata?key={encoded_key}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gone_res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn test_multipart_copy_move_delete_tags_presign_gated() {
    let mut store = StatefulS3Store::default();
    store.buckets.insert("ops".to_string(), Default::default());
    let shared_store = Arc::new(Mutex::new(store));
    let mock = start_mock_s3(MockS3Mode::Stateful(shared_store.clone())).await;
    let (_dir, _state, app) = build_test_app_with_toml(None);

    create_profile(
        &app,
        json!({
            "id": "rw-ops",
            "name": "RW Ops",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK_RW",
            "secret_access_key": "SK_RW",
            "force_path_style": true
        }),
    )
    .await;

    // 1. Create Folder
    let fld_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/folders")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "prefix": "", "name": "videos" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fld_res.status(), StatusCode::CREATED);
    let fld_json: Value =
        serde_json::from_slice(&to_bytes(fld_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(fld_json["key"], "videos/");

    // 2. Multipart upload (initiate -> 2 parts -> complete)
    let mpu_key = "videos/movie.mp4";
    let init_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/multipart/initiate?key={mpu_key}"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "content_type": "video/mp4" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(init_res.status(), StatusCode::OK);
    let init_json: Value =
        serde_json::from_slice(&to_bytes(init_res.into_body(), 65536).await.unwrap()).unwrap();
    let upload_id = init_json["upload_id"].as_str().unwrap().to_string();

    let p1_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/multipart/{upload_id}/parts/1?key={mpu_key}"
                ))
                .body(Body::from("HELLO-"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p1_res.status(), StatusCode::OK);
    let p1_json: Value =
        serde_json::from_slice(&to_bytes(p1_res.into_body(), 65536).await.unwrap()).unwrap();

    let p2_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/multipart/{upload_id}/parts/2?key={mpu_key}"
                ))
                .body(Body::from("WORLD"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(p2_res.status(), StatusCode::OK);
    let p2_json: Value =
        serde_json::from_slice(&to_bytes(p2_res.into_body(), 65536).await.unwrap()).unwrap();

    let comp_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/multipart/{upload_id}/complete?key={mpu_key}"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "parts": [
                            { "part_number": 1, "etag": p1_json["etag"] },
                            { "part_number": 2, "etag": p2_json["etag"] }
                        ]
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(comp_res.status(), StatusCode::OK);

    // Verify reassembled content via download
    let dl_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/object/download?key={mpu_key}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        to_bytes(dl_res.into_body(), 65536).await.unwrap().as_ref(),
        b"HELLO-WORLD"
    );

    // 3. Tags PUT & GET
    let put_tags_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/object/tags?key={mpu_key}"
                ))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "tags": [{ "key": "album", "value": "vacation" }] }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put_tags_res.status(), StatusCode::OK);

    let get_tags_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!(
                    "/api/v1/profiles/rw-ops/buckets/ops/object/tags?key={mpu_key}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let tags_json: Value =
        serde_json::from_slice(&to_bytes(get_tags_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(tags_json["tags"][0]["key"], "album");
    assert_eq!(tags_json["tags"][0]["value"], "vacation");

    // 4. Copy & conflict guard (!overwrite -> 409)
    let copy_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/objects/copy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "source_key": mpu_key,
                        "destination_key": "videos/copy.mp4"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let copy_status = copy_res.status();
    let copy_body =
        String::from_utf8_lossy(&to_bytes(copy_res.into_body(), 65536).await.unwrap()).into_owned();
    assert_eq!(copy_status, StatusCode::OK, "copy_body={copy_body}");

    let conflict_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/objects/copy")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "source_key": mpu_key,
                        "destination_key": "videos/copy.mp4",
                        "overwrite": false
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let conflict_status = conflict_res.status();
    let conflict_body =
        String::from_utf8_lossy(&to_bytes(conflict_res.into_body(), 65536).await.unwrap())
            .into_owned();
    assert_eq!(
        conflict_status,
        StatusCode::CONFLICT,
        "conflict_body={conflict_body}"
    );

    // 5. Move / Rename (copy.mp4 -> renamed.mp4)
    let move_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/objects/move")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "source_key": "videos/copy.mp4",
                        "destination_key": "videos/renamed.mp4"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(move_res.status(), StatusCode::OK);
    {
        let g = shared_store.lock().unwrap();
        let b = g.buckets.get("ops").unwrap();
        assert!(!b.contains_key("videos/copy.mp4"));
        assert!(b.contains_key("videos/renamed.mp4"));
    }

    // 6. Presign GET URL & actually fetch over HTTP
    let presign_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/object/presign")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "key": "videos/renamed.mp4",
                        "method": "GET",
                        "expires_in_secs": 300
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(presign_res.status(), StatusCode::OK);
    let presign_json: Value =
        serde_json::from_slice(&to_bytes(presign_res.into_body(), 65536).await.unwrap()).unwrap();
    let presigned_url = presign_json["url"].as_str().unwrap();
    assert!(presigned_url.contains("X-Amz-Signature="));

    let fetched = http_get_raw(presigned_url).await;
    assert!(fetched.starts_with("HTTP/1.1 200"));
    assert!(fetched.ends_with("HELLO-WORLD"));

    // 7. Batch delete with recursive_prefix confirmation guard
    let unconfirmed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/objects/delete-batch")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "recursive_prefix": "videos/" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let confirmed = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/objects/delete-batch")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({
                        "recursive_prefix": "videos/",
                        "confirm_prefix": "videos/"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(confirmed.status(), StatusCode::OK);
    let del_json: Value =
        serde_json::from_slice(&to_bytes(confirmed.into_body(), 65536).await.unwrap()).unwrap();
    assert!(del_json["deleted"].as_array().unwrap().len() >= 2);
    assert!(
        shared_store
            .lock()
            .unwrap()
            .buckets
            .get("ops")
            .unwrap()
            .is_empty()
    );

    // 8. Permission-gated 403 rejection when S3 denies writes
    shared_store.lock().unwrap().deny_writes = true;
    let denied_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/rw-ops/buckets/ops/folders")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "prefix": "", "name": "blocked" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(denied_res.status(), StatusCode::FORBIDDEN);
    let denied_json: Value =
        serde_json::from_slice(&to_bytes(denied_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(denied_json["error"]["code"], "S3_ACCESS_DENIED");

    // Passive 403 learning must now show write_object = denied in bucket permissions
    let perms_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/rw-ops/buckets/ops/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let perms_json: Value =
        serde_json::from_slice(&to_bytes(perms_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(
        perms_json["capabilities"]["write_object"]["status"],
        "denied"
    );
    assert_eq!(
        perms_json["capabilities"]["write_object"]["source"],
        "observed_error"
    );
}

async fn http_get_raw(full_url: &str) -> String {
    let parsed = url::Url::parse(full_url).unwrap();
    let host = parsed.host_str().unwrap();
    let port = parsed.port_or_known_default().unwrap();
    let path_and_query = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };

    let mut stream = TcpStream::connect((host, port)).await.unwrap();
    let req = format!(
        "GET {path_and_query} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    String::from_utf8_lossy(&buf).into_owned()
}
