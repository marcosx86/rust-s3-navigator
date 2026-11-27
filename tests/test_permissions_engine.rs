mod common;

use axum::{
    body::{Body, to_bytes},
    http::{Request, StatusCode, header},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use rust_s3_navigator::permissions::{
    CapabilityKey, PolicyEvalContext, PolicyVerdict, acl_eval::ALL_USERS_URI,
    evaluate_bucket_policy,
};

use common::{
    MockBucketBehavior, MockEndpointRule, MockS3Mode, build_test_app_with_toml, start_mock_s3,
};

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

#[test]
fn test_iam_policy_explicit_deny_overrides_allow() {
    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "AllowAllPhotos",
                "Effect": "Allow",
                "Principal": "*",
                "Action": ["s3:GetObject", "s3:ListBucket"],
                "Resource": ["arn:aws:s3:::photos", "arn:aws:s3:::photos/*"]
            },
            {
                "Sid": "DenyPrivatePrefix",
                "Effect": "Deny",
                "Principal": {"AWS": "*"},
                "Action": "s3:GetObject",
                "Resource": "arn:aws:s3:::photos/private/*"
            }
        ]
    })
    .to_string();

    let public_ctx = PolicyEvalContext {
        bucket: "photos".to_string(),
        effective_prefix: "public/".to_string(),
        key: None,
        anonymous: false,
    };
    let public_eval = evaluate_bucket_policy(&policy, &public_ctx).unwrap();
    assert!(matches!(
        public_eval.verdicts.get(&CapabilityKey::ReadObject),
        Some(PolicyVerdict::ExplicitAllow { .. })
    ));

    let private_ctx = PolicyEvalContext {
        bucket: "photos".to_string(),
        effective_prefix: "private/".to_string(),
        key: None,
        anonymous: false,
    };
    let private_eval = evaluate_bucket_policy(&policy, &private_ctx).unwrap();
    assert!(matches!(
        private_eval.verdicts.get(&CapabilityKey::ReadObject),
        Some(PolicyVerdict::ExplicitDeny { sid: Some(s) }) if s == "DenyPrivatePrefix"
    ));
}

#[test]
fn test_iam_prefix_condition_and_not_action() {
    let policy = json!({
        "Version": "2012-10-17",
        "Statement": [
            {
                "Sid": "AllowAlbumsPrefixList",
                "Effect": "Allow",
                "Principal": "*",
                "Action": "s3:ListBucket",
                "Resource": "arn:aws:s3:::photos",
                "Condition": {
                    "StringLike": {
                        "s3:prefix": ["albums/*"]
                    }
                }
            },
            {
                "Sid": "DenyEverythingExceptDelete",
                "Effect": "Deny",
                "Principal": "*",
                "NotAction": ["s3:DeleteObject"],
                "Resource": "arn:aws:s3:::photos/locked/*"
            }
        ]
    })
    .to_string();

    let albums_ctx = PolicyEvalContext {
        bucket: "photos".to_string(),
        effective_prefix: "albums/2026/".to_string(),
        key: None,
        anonymous: false,
    };
    let albums_eval = evaluate_bucket_policy(&policy, &albums_ctx).unwrap();
    assert!(matches!(
        albums_eval.verdicts.get(&CapabilityKey::ListObjects),
        Some(PolicyVerdict::ExplicitAllow { .. })
    ));

    let other_ctx = PolicyEvalContext {
        bucket: "photos".to_string(),
        effective_prefix: "other/".to_string(),
        key: None,
        anonymous: false,
    };
    let other_eval = evaluate_bucket_policy(&policy, &other_ctx).unwrap();
    assert_eq!(
        other_eval.verdicts.get(&CapabilityKey::ListObjects),
        Some(&PolicyVerdict::NoMatch)
    );

    let locked_ctx = PolicyEvalContext {
        bucket: "photos".to_string(),
        effective_prefix: "locked/".to_string(),
        key: None,
        anonymous: false,
    };
    let locked_eval = evaluate_bucket_policy(&policy, &locked_ctx).unwrap();
    assert!(matches!(
        locked_eval.verdicts.get(&CapabilityKey::ReadObject),
        Some(PolicyVerdict::ExplicitDeny { .. })
    ));
    // DeleteObject was excluded via NotAction so it is NOT matched by Deny
    assert_eq!(
        locked_eval.verdicts.get(&CapabilityKey::DeleteObject),
        Some(&PolicyVerdict::NoMatch)
    );
}

#[tokio::test]
async fn test_anonymous_acl_and_policy_evaluation() {
    let mock = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "public-media".to_string(),
        sample_keys: vec!["photo.jpg".to_string()],
        policy: MockEndpointRule::Denied,
        bucket_acl_grants: MockEndpointRule::Allow(vec![(ALL_USERS_URI, "READ")]),
        list_objects_allowed: true,
        read_object_allowed: true,
        ..Default::default()
    }))
    .await;

    let (_dir, _state, app) = build_test_app_with_toml(None);
    create_profile(
        &app,
        json!({
            "id": "anon-public",
            "name": "Anon Public",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "anonymous": true,
            "force_path_style": true,
            "default_bucket": "public-media"
        }),
    )
    .await;

    let svc_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/anon-public/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svc_res.status(), StatusCode::OK);
    let svc_json: Value =
        serde_json::from_slice(&to_bytes(svc_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(svc_json["capabilities"]["list_buckets"]["status"], "denied");
    assert_eq!(
        svc_json["capabilities"]["list_buckets"]["source"],
        "default_anonymous"
    );

    let bkt_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/anon-public/buckets/public-media/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bkt_res.status(), StatusCode::OK);
    let bkt_json: Value =
        serde_json::from_slice(&to_bytes(bkt_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(bkt_json["summary_badge"], "read-only");
    assert_eq!(bkt_json["acl_evaluated"], true);
    assert_eq!(
        bkt_json["capabilities"]["list_objects"]["status"],
        "allowed"
    );
    assert_eq!(bkt_json["capabilities"]["read_object"]["status"], "allowed");
    assert_eq!(bkt_json["capabilities"]["write_object"]["status"], "denied");
    assert_eq!(
        bkt_json["capabilities"]["delete_object"]["status"],
        "denied"
    );
    assert_eq!(bkt_json["capabilities"]["presign_get"]["status"], "denied");
    assert_eq!(bkt_json["capabilities"]["presign_put"]["status"], "denied");

    // Inspect /acl endpoint cleanly
    let acl_res = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/anon-public/buckets/public-media/acl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(acl_res.status(), StatusCode::OK);
    let acl_json: Value =
        serde_json::from_slice(&to_bytes(acl_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(acl_json["supported"], true);
    assert_eq!(acl_json["grants"][0]["permission"], "READ");
}

#[tokio::test]
async fn test_probe_distinguishes_list_only_vs_read_only_vs_read_write() {
    let (_dir, _state, app) = build_test_app_with_toml(None);

    // 1. List-only: ListObjects=200, GetObject=403
    let mock_list_only = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "list-bucket".to_string(),
        sample_keys: vec!["item.jpg".to_string()],
        list_objects_allowed: true,
        read_object_allowed: false,
        read_tags_allowed: false,
        write_multipart_allowed: false,
        ..Default::default()
    }))
    .await;
    create_profile(
        &app,
        json!({
            "id": "list-only",
            "name": "List Only",
            "endpoint_url": mock_list_only.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK1",
            "secret_access_key": "SK1",
            "force_path_style": true
        }),
    )
    .await;

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/list-only/buckets/list-bucket/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let list_json: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(list_json["summary_badge"], "list-only");
    assert_eq!(
        list_json["capabilities"]["list_objects"]["status"],
        "allowed"
    );
    assert_eq!(list_json["capabilities"]["read_object"]["status"], "denied");
    assert_eq!(list_json["write_probe_executed"], false);

    // 2. Read-only: List=200, Get=206, opt-in CreateMultipartUpload=403
    let mock_ro = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "ro-bucket".to_string(),
        sample_keys: vec!["photo.jpg".to_string()],
        list_objects_allowed: true,
        read_object_allowed: true,
        write_multipart_allowed: false,
        policy: MockEndpointRule::Allow(
            json!({
                "Version": "2012-10-17",
                "Statement": [{
                    "Effect": "Allow",
                    "Principal": "*",
                    "Action": "s3:GetObject",
                    "Resource": "arn:aws:s3:::ro-bucket/*"
                }]
            })
            .to_string(),
        ),
        policy_is_public: true,
        ..Default::default()
    }))
    .await;
    create_profile(
        &app,
        json!({
            "id": "read-only",
            "name": "Read Only",
            "endpoint_url": mock_ro.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK2",
            "secret_access_key": "SK2",
            "force_path_style": true
        }),
    )
    .await;

    let ro_probe = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/read-only/buckets/ro-bucket/permissions/probe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "include_write_probe": true, "force_refresh": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ro_probe.status(), StatusCode::OK);
    let ro_json: Value =
        serde_json::from_slice(&to_bytes(ro_probe.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(ro_json["summary_badge"], "read-only");
    assert_eq!(ro_json["write_probe_executed"], true);
    assert_eq!(ro_json["capabilities"]["read_object"]["status"], "allowed");
    assert_eq!(ro_json["capabilities"]["write_object"]["status"], "denied");
    assert_eq!(ro_json["capabilities"]["copy_object"]["status"], "denied");

    // Inspect /policy endpoint + unsupported /acl endpoint
    let pol_res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/read-only/buckets/ro-bucket/policy")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let pol_json: Value =
        serde_json::from_slice(&to_bytes(pol_res.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(pol_json["has_policy"], true);
    assert_eq!(pol_json["is_public"], true);

    let acl_unsup = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/read-only/buckets/ro-bucket/acl")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let acl_unsup_json: Value =
        serde_json::from_slice(&to_bytes(acl_unsup.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(acl_unsup_json["supported"], false);

    // 3. Read-Write: opt-in CreateMultipartUpload=200 + AbortMultipartUpload=204 leaving ZERO uploads/objects
    let mock_rw = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "rw-bucket".to_string(),
        sample_keys: vec!["photo.jpg".to_string()],
        list_objects_allowed: true,
        read_object_allowed: true,
        write_multipart_allowed: true,
        abort_multipart_allowed: true,
        ..Default::default()
    }))
    .await;
    create_profile(
        &app,
        json!({
            "id": "read-write",
            "name": "Read Write",
            "endpoint_url": mock_rw.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK3",
            "secret_access_key": "SK3",
            "force_path_style": true
        }),
    )
    .await;

    let rw_probe = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/read-write/buckets/rw-bucket/permissions/probe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "include_write_probe": true, "force_refresh": true }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rw_probe.status(), StatusCode::OK);
    let rw_json: Value =
        serde_json::from_slice(&to_bytes(rw_probe.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(rw_json["summary_badge"], "read-write");
    assert_eq!(rw_json["write_probe_executed"], true);
    assert_eq!(rw_json["capabilities"]["write_object"]["status"], "allowed");
    assert_eq!(
        rw_json["capabilities"]["write_object"]["source"],
        "write_probe"
    );
    assert_eq!(
        rw_json["capabilities"]["abort_multipart_upload"]["status"],
        "allowed"
    );
    assert_eq!(rw_json["capabilities"]["copy_object"]["status"], "allowed");
    assert!(
        mock_rw.active_multipart_uploads.lock().unwrap().is_empty(),
        "opt-in write probe must abort its multipart upload immediately"
    );
    assert!(
        mock_rw.committed_objects.lock().unwrap().is_empty(),
        "opt-in write probe must commit zero objects"
    );
}

#[tokio::test]
async fn test_passive_403_learning_updates_cache() {
    let mock = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "media".to_string(),
        sample_keys: vec!["clip.mp4".to_string()],
        ..Default::default()
    }))
    .await;
    let (_dir, state, app) = build_test_app_with_toml(None);

    create_profile(
        &app,
        json!({
            "id": "passive-test",
            "name": "Passive Learning",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK4",
            "secret_access_key": "SK4",
            "force_path_style": true
        }),
    )
    .await;

    // Initial evaluation without write probe leaves write_object as unknown
    let res1 = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/passive-test/buckets/media/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json1: Value =
        serde_json::from_slice(&to_bytes(res1.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(json1["capabilities"]["write_object"]["status"], "unknown");

    let profile = state
        .config
        .get_effective_profile("passive-test")
        .await
        .unwrap();

    // Unknown write_object permits initial enforcement check
    state
        .permissions
        .require_capability(
            &profile,
            "media",
            Some("albums/"),
            false,
            CapabilityKey::WriteObject,
        )
        .await
        .expect("unknown capability allows live attempt");

    // Simulate live S3 returning 403 AccessDenied and passive engine learning
    state
        .permissions
        .record_observed_denial(
            &profile,
            "media",
            "albums/",
            CapabilityKey::WriteObject,
            "PutObject returned 403 AccessDenied",
        )
        .await;

    // Subsequent GET .../permissions reflects observed_error denial + derived copy/move/presign_put denials
    let res2 = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/passive-test/buckets/media/permissions?prefix=albums/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let json2: Value =
        serde_json::from_slice(&to_bytes(res2.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(json2["capabilities"]["write_object"]["status"], "denied");
    assert_eq!(
        json2["capabilities"]["write_object"]["source"],
        "observed_error"
    );
    assert_eq!(json2["capabilities"]["copy_object"]["status"], "denied");
    assert_eq!(json2["capabilities"]["rename_or_move"]["status"], "denied");
    assert_eq!(json2["capabilities"]["presign_put"]["status"], "denied");

    // Subsequent require_capability must block with 403 S3_ACCESS_DENIED immediately
    let err = state
        .permissions
        .require_capability(
            &profile,
            "media",
            Some("albums/photo.jpg"),
            true,
            CapabilityKey::WriteObject,
        )
        .await
        .expect_err("cached observed denial must block subsequent calls");
    assert_eq!(err.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn test_root_prefix_enforced_before_permission_eval() {
    let mock = start_mock_s3(MockS3Mode::Behavior(MockBucketBehavior {
        bucket: "shared".to_string(),
        sample_keys: vec!["media/img.jpg".to_string()],
        ..Default::default()
    }))
    .await;
    let (_dir, _state, app) = build_test_app_with_toml(None);

    create_profile(
        &app,
        json!({
            "id": "jailed",
            "name": "Jailed Profile",
            "endpoint_url": mock.endpoint_url,
            "region": "us-east-1",
            "access_key_id": "AK5",
            "secret_access_key": "SK5",
            "force_path_style": true,
            "root_prefix": "media/"
        }),
    )
    .await;

    // Outside root_prefix: prefix=private/
    let res_prefix = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/jailed/buckets/shared/permissions?prefix=private/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_prefix.status(), StatusCode::FORBIDDEN);
    let err_prefix: Value =
        serde_json::from_slice(&to_bytes(res_prefix.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(err_prefix["error"]["code"], "S3_ACCESS_DENIED");
    assert!(
        err_prefix["error"]["message"]
            .as_str()
            .unwrap()
            .contains("outside root_prefix")
    );

    // Traversal escaping root_prefix in probe POST
    let res_probe = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/profiles/jailed/buckets/shared/permissions/probe")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    json!({ "prefix": "media/../private/" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_probe.status(), StatusCode::FORBIDDEN);

    // Key outside root_prefix in ACL inspection
    let res_acl = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/jailed/buckets/shared/acl?key=other/file.jpg")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_acl.status(), StatusCode::FORBIDDEN);

    // Confirm ZERO S3 calls were issued for any of those rejected requests
    assert!(
        mock.recorded.lock().unwrap().is_empty(),
        "root_prefix violations must reject before touching S3"
    );

    // Valid prefix inside root_prefix ("") maps cleanly to effective_prefix = "media/"
    let res_ok = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/profiles/jailed/buckets/shared/permissions")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res_ok.status(), StatusCode::OK);
    let ok_json: Value =
        serde_json::from_slice(&to_bytes(res_ok.into_body(), 65536).await.unwrap()).unwrap();
    assert_eq!(ok_json["effective_prefix"], "media/");
    assert_eq!(ok_json["capabilities"]["read_object"]["status"], "allowed");
}
