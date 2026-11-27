use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use moka::future::Cache;
use tokio::sync::Mutex;

use crate::config::EffectiveProfile;
use crate::error::AppError;
use crate::navigation::types::{
    BreadcrumbItem, BucketEntry, BucketListResponse, ListObjectsQuery, MediaFilter, MediaKind,
    NavItem, NavItemKind, ObjectListResponse, PaginationMode, PicasaPagination, SortField,
    SortOrder, build_picasa_page_window, classify_media_kind,
};
use crate::permissions::probes::{ProbeErrorKind, classify_probe_error};
use crate::permissions::{
    CapabilityKey, PermissionEngine, enforce_root_prefix_scope, normalize_root_prefix,
};
use crate::s3::{S3ClientFactory, classify_sdk_error};

/// Cached listing state for a prefix: either full in-memory snapshot or page cursor bookmarks.
#[derive(Debug, Clone)]
pub enum PrefixCacheEntry {
    Indexed(Arc<PrefixSnapshot>),
    Bookmarked(Arc<Mutex<BookmarkedPrefixState>>),
}

#[derive(Debug, Clone)]
pub struct PrefixSnapshot {
    pub items: Vec<NavItem>,
}

#[derive(Debug)]
pub struct BookmarkedPrefixState {
    pub per_page: u32,
    pub tokens: HashMap<u32, Option<String>>,
    pub explored_max_page: u32,
    pub has_more_after_max: bool,
}

impl BookmarkedPrefixState {
    fn new(per_page: u32) -> Self {
        let mut tokens = HashMap::new();
        tokens.insert(1, None);
        Self {
            per_page,
            tokens,
            explored_max_page: 1,
            has_more_after_max: true,
        }
    }
}

/// Core navigation, bucket fallback, and hybrid Picasa pagination service.
#[derive(Clone)]
pub struct NavigationService {
    pub(crate) s3: Arc<S3ClientFactory>,
    pub(crate) permissions: Arc<PermissionEngine>,
    index_max_entries: usize,
    prefix_cache: Cache<(String, u64, String, String), PrefixCacheEntry>,
}

impl std::fmt::Debug for NavigationService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NavigationService")
            .field("index_max_entries", &self.index_max_entries)
            .finish_non_exhaustive()
    }
}

impl NavigationService {
    pub fn new(
        s3: Arc<S3ClientFactory>,
        permissions: Arc<PermissionEngine>,
        index_max_entries: usize,
        index_ttl_secs: u64,
    ) -> Self {
        Self {
            s3,
            permissions,
            index_max_entries,
            prefix_cache: Cache::builder()
                .max_capacity(512)
                .time_to_live(Duration::from_secs(index_ttl_secs))
                .build(),
        }
    }

    /// Lists accessible buckets, falling back to `profile.default_bucket` when `ListBuckets` is denied.
    pub async fn list_buckets(
        &self,
        profile: &EffectiveProfile,
    ) -> Result<BucketListResponse, AppError> {
        let client = self.s3.get_or_build(profile).await?;
        let p = &profile.stored;

        if !p.anonymous {
            match client.list_buckets().send().await {
                Ok(out) => {
                    let buckets = out
                        .buckets()
                        .iter()
                        .filter_map(|b| {
                            b.name().map(|name| BucketEntry {
                                name: name.to_string(),
                                creation_date: b.creation_date().and_then(aws_dt_to_chrono),
                                access: "listed".to_string(),
                            })
                        })
                        .collect();
                    return Ok(BucketListResponse {
                        profile_id: p.id.clone(),
                        source: "list_buckets".to_string(),
                        list_buckets_denied: false,
                        buckets,
                        warning: None,
                    });
                }
                Err(err) => {
                    let (code, msg) = classify_sdk_error(&err);
                    if code != "S3_ACCESS_DENIED" {
                        return Err(match code.as_str() {
                            "S3_TIMEOUT" => AppError::s3_timeout(msg),
                            _ => AppError::s3_unreachable(msg),
                        });
                    }
                }
            }
        }

        // Single-bucket fallback when ListBuckets is 403 or profile is anonymous
        if let Some(ref default_bucket) = p.default_bucket {
            let root = normalize_root_prefix(p.root_prefix.as_deref()).unwrap_or_default();
            let head_ok = client
                .head_bucket()
                .bucket(default_bucket)
                .send()
                .await
                .is_ok();
            let list_ok = if !head_ok {
                let mut req = client
                    .list_objects_v2()
                    .bucket(default_bucket)
                    .delimiter("/")
                    .max_keys(1);
                if !root.is_empty() {
                    req = req.prefix(root);
                }
                req.send().await.is_ok()
            } else {
                true
            };

            let warning = if list_ok {
                Some(format!(
                    "ListBuckets is unavailable; showing configured default_bucket '{default_bucket}'."
                ))
            } else {
                Some(format!(
                    "ListBuckets denied and probing default_bucket '{default_bucket}' failed; enter a bucket manually or check permissions."
                ))
            };

            return Ok(BucketListResponse {
                profile_id: p.id.clone(),
                source: "default_bucket_fallback".to_string(),
                list_buckets_denied: true,
                buckets: vec![BucketEntry {
                    name: default_bucket.clone(),
                    creation_date: None,
                    access: "direct_configured".to_string(),
                }],
                warning,
            });
        }

        Ok(BucketListResponse {
            profile_id: p.id.clone(),
            source: "denied".to_string(),
            list_buckets_denied: true,
            buckets: Vec::new(),
            warning: Some(
                "ListBuckets was denied and no default_bucket is configured; enter a bucket name manually."
                    .to_string(),
            ),
        })
    }

    /// Hybrid Picasa-style paginated listing of folders and objects under a bucket prefix.
    pub async fn list_objects(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        query: &ListObjectsQuery,
    ) -> Result<ObjectListResponse, AppError> {
        if query.page == 0 {
            return Err(AppError::validation("page must be >= 1."));
        }
        if !(1..=500).contains(&query.per_page) {
            return Err(AppError::validation("per_page must be between 1 and 500."));
        }

        let (effective_prefix, _) = self
            .permissions
            .require_capability(
                profile,
                bucket,
                query.prefix.as_deref(),
                false,
                CapabilityKey::ListObjects,
            )
            .await?;

        let cache_key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.clone(),
        );

        let entry = if query.refresh {
            self.prefix_cache.invalidate(&cache_key).await;
            self.load_prefix_entry(profile, bucket, &effective_prefix, &cache_key)
                .await?
        } else if let Some(cached) = self.prefix_cache.get(&cache_key).await {
            cached
        } else {
            self.load_prefix_entry(profile, bucket, &effective_prefix, &cache_key)
                .await?
        };

        let breadcrumbs = build_breadcrumbs(
            bucket,
            normalize_root_prefix(profile.stored.root_prefix.as_deref()).as_deref(),
            &effective_prefix,
        );

        let effective_permissions = self
            .permissions
            .evaluate_bucket_permissions(
                profile,
                bucket,
                Some(&effective_prefix),
                None,
                false,
                false,
            )
            .await?;

        match entry {
            PrefixCacheEntry::Indexed(snapshot) => {
                let (items, pagination) = paginate_indexed_snapshot(&snapshot, query);
                Ok(ObjectListResponse {
                    bucket: bucket.to_string(),
                    prefix: query.prefix.clone().unwrap_or_default(),
                    effective_prefix,
                    breadcrumbs,
                    items,
                    pagination,
                    effective_permissions,
                })
            }
            PrefixCacheEntry::Bookmarked(bm_state) => {
                let (items, pagination) = self
                    .paginate_bookmarked(profile, bucket, &effective_prefix, bm_state, query)
                    .await?;
                Ok(ObjectListResponse {
                    bucket: bucket.to_string(),
                    prefix: query.prefix.clone().unwrap_or_default(),
                    effective_prefix,
                    breadcrumbs,
                    items,
                    pagination,
                    effective_permissions,
                })
            }
        }
    }

    pub async fn get_cached_snapshot(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
    ) -> Option<Arc<PrefixSnapshot>> {
        let key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.to_string(),
        );
        match self.prefix_cache.get(&key).await {
            Some(PrefixCacheEntry::Indexed(snapshot)) => Some(snapshot),
            _ => None,
        }
    }

    pub async fn invalidate_prefix(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
    ) {
        let key = (
            profile.stored.id.clone(),
            profile.revision,
            bucket.to_string(),
            effective_prefix.to_string(),
        );
        self.prefix_cache.invalidate(&key).await;
    }

    pub async fn invalidate_for_key(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        key_or_prefix: &str,
    ) {
        let parent = parent_prefix_for_key(key_or_prefix);
        self.invalidate_prefix(profile, bucket, &parent).await;
    }

    async fn load_prefix_entry(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        cache_key: &(String, u64, String, String),
    ) -> Result<PrefixCacheEntry, AppError> {
        let client = self.s3.get_or_build(profile).await?;
        let mut collected = Vec::new();
        let mut continuation: Option<String> = None;

        let batch_size = (self.index_max_entries.saturating_add(1)).min(1000) as i32;

        loop {
            let mut req = client
                .list_objects_v2()
                .bucket(bucket)
                .delimiter("/")
                .max_keys(batch_size);
            if !effective_prefix.is_empty() {
                req = req.prefix(effective_prefix);
            }
            if let Some(ref tok) = continuation {
                req = req.continuation_token(tok);
            }

            let out = req.send().await.map_err(|err| {
                self.classify_list_error_blocking_note(bucket, effective_prefix, &err)
            });

            let out = match out {
                Ok(o) => o,
                Err((denied_msg, err)) => {
                    if denied_msg {
                        self.permissions
                            .record_observed_denial(
                                profile,
                                bucket,
                                effective_prefix,
                                CapabilityKey::ListObjects,
                                format!("ListObjectsV2 denied on s3://{bucket}/{effective_prefix}"),
                            )
                            .await;
                    }
                    return Err(err);
                }
            };

            for cp in out.common_prefixes() {
                if let Some(p) = cp.prefix()
                    && p != effective_prefix
                {
                    collected.push(folder_nav_item(p, effective_prefix));
                }
            }

            for obj in out.contents() {
                if let Some(k) = obj.key()
                    && k != effective_prefix
                {
                    collected.push(object_nav_item(
                        k,
                        effective_prefix,
                        obj.size().unwrap_or(0).max(0) as u64,
                        obj.last_modified().and_then(aws_dt_to_chrono),
                        obj.e_tag().map(strip_etag_quotes),
                        obj.storage_class().map(|s| s.as_str().to_string()),
                    ));
                }
            }

            let is_truncated = out.is_truncated().unwrap_or(false);
            if collected.len() > self.index_max_entries && is_truncated {
                let entry = PrefixCacheEntry::Bookmarked(Arc::new(Mutex::new(
                    BookmarkedPrefixState::new(48),
                )));
                self.prefix_cache
                    .insert(cache_key.clone(), entry.clone())
                    .await;
                return Ok(entry);
            }

            if !is_truncated {
                break;
            }
            continuation = out.next_continuation_token().map(str::to_string);
            if continuation.is_none() {
                break;
            }
        }

        let entry = PrefixCacheEntry::Indexed(Arc::new(PrefixSnapshot { items: collected }));
        self.prefix_cache
            .insert(cache_key.clone(), entry.clone())
            .await;
        Ok(entry)
    }

    async fn paginate_bookmarked(
        &self,
        profile: &EffectiveProfile,
        bucket: &str,
        effective_prefix: &str,
        bm_state: Arc<Mutex<BookmarkedPrefixState>>,
        query: &ListObjectsQuery,
    ) -> Result<(Vec<NavItem>, PicasaPagination), AppError> {
        let client = self.s3.get_or_build(profile).await?;
        let mut guard = bm_state.lock().await;
        if guard.per_page != query.per_page {
            *guard = BookmarkedPrefixState::new(query.per_page);
        }

        let mut start_page = 1u32;
        for &p in guard.tokens.keys() {
            if p <= query.page && p > start_page {
                start_page = p;
            }
        }

        let mut current_page = start_page;
        let mut current_token = guard.tokens.get(&current_page).cloned().flatten();
        let mut page_items = Vec::new();
        let mut has_next = false;

        while current_page <= query.page {
            let mut req = client
                .list_objects_v2()
                .bucket(bucket)
                .delimiter("/")
                .max_keys(query.per_page as i32);
            if !effective_prefix.is_empty() {
                req = req.prefix(effective_prefix);
            }
            if let Some(ref tok) = current_token {
                req = req.continuation_token(tok);
            }

            let out = match req.send().await {
                Ok(o) => o,
                Err(err) => {
                    let (denied, app_err) =
                        self.classify_list_error_blocking_note(bucket, effective_prefix, &err);
                    if denied {
                        self.permissions
                            .record_observed_denial(
                                profile,
                                bucket,
                                effective_prefix,
                                CapabilityKey::ListObjects,
                                format!("ListObjectsV2 denied on s3://{bucket}/{effective_prefix}"),
                            )
                            .await;
                    }
                    return Err(app_err);
                }
            };

            let is_truncated = out.is_truncated().unwrap_or(false);
            let next_tok = out.next_continuation_token().map(str::to_string);
            has_next = is_truncated && next_tok.is_some();

            if has_next {
                guard.tokens.insert(current_page + 1, next_tok.clone());
                guard.explored_max_page = guard.explored_max_page.max(current_page + 1);
                guard.has_more_after_max = true;
            } else {
                guard.explored_max_page = guard.explored_max_page.max(current_page);
                guard.has_more_after_max = false;
            }

            if current_page == query.page {
                for cp in out.common_prefixes() {
                    if let Some(p) = cp.prefix()
                        && p != effective_prefix
                    {
                        page_items.push(folder_nav_item(p, effective_prefix));
                    }
                }
                for obj in out.contents() {
                    if let Some(k) = obj.key()
                        && k != effective_prefix
                    {
                        page_items.push(object_nav_item(
                            k,
                            effective_prefix,
                            obj.size().unwrap_or(0).max(0) as u64,
                            obj.last_modified().and_then(aws_dt_to_chrono),
                            obj.e_tag().map(strip_etag_quotes),
                            obj.storage_class().map(|s| s.as_str().to_string()),
                        ));
                    }
                }
                break;
            }

            if !has_next {
                // Requested page is past the end of the prefix.
                page_items.clear();
                break;
            }

            current_token = next_tok;
            current_page += 1;
        }

        let filtered = filter_and_sort_items(&page_items, query);
        let known_total_pages = if guard.has_more_after_max {
            guard.explored_max_page
        } else {
            guard.explored_max_page.max(1)
        };
        let pages = build_picasa_page_window(query.page.min(known_total_pages), known_total_pages);

        let pagination = PicasaPagination {
            page: query.page,
            per_page: query.per_page,
            total_items: None,
            total_folders: None,
            total_objects: None,
            total_pages: known_total_pages,
            has_prev: query.page > 1,
            has_next,
            mode: PaginationMode::Bookmarked,
            truncated: true,
            pages,
            warning: Some(format!(
                "Large prefix (>{} items): using streaming page bookmarks.",
                self.index_max_entries
            )),
        };

        Ok((filtered, pagination))
    }

    fn classify_list_error_blocking_note<E>(
        &self,
        bucket: &str,
        effective_prefix: &str,
        err: &aws_sdk_s3::error::SdkError<E>,
    ) -> (bool, AppError)
    where
        E: aws_smithy_types::error::metadata::ProvideErrorMetadata + std::fmt::Debug,
    {
        match classify_probe_error(err) {
            ProbeErrorKind::Denied(code) => (
                true,
                AppError::s3_access_denied(
                    "list_objects",
                    format!("s3://{bucket}/{effective_prefix}"),
                    format!("S3 denied ListObjectsV2 ({code})."),
                ),
            ),
            ProbeErrorKind::NotFound(code) => (
                false,
                AppError::s3_not_found(
                    format!("s3://{bucket}"),
                    format!("Bucket '{bucket}' not found ({code})."),
                ),
            ),
            ProbeErrorKind::Unsupported(code) => (
                false,
                AppError::validation(format!("ListObjectsV2 unsupported ({code}).")),
            ),
            ProbeErrorKind::Transient(msg) => {
                if msg.contains("timed out") {
                    (false, AppError::s3_timeout(msg))
                } else {
                    (false, AppError::s3_unreachable(msg))
                }
            }
        }
    }
}

fn paginate_indexed_snapshot(
    snapshot: &PrefixSnapshot,
    query: &ListObjectsQuery,
) -> (Vec<NavItem>, PicasaPagination) {
    let filtered = filter_and_sort_items(&snapshot.items, query);
    let total_items = filtered.len();
    let total_folders = filtered
        .iter()
        .filter(|i| i.kind == NavItemKind::Folder)
        .count();
    let total_objects = total_items.saturating_sub(total_folders);

    let per_page = query.per_page.max(1) as usize;
    let total_pages = if total_items == 0 {
        1
    } else {
        total_items.div_ceil(per_page) as u32
    };

    let start = ((query.page as usize).saturating_sub(1)).saturating_mul(per_page);
    let items = if start >= total_items {
        Vec::new()
    } else {
        let end = (start + per_page).min(total_items);
        filtered[start..end].to_vec()
    };

    let pages = build_picasa_page_window(query.page, total_pages);
    let pagination = PicasaPagination {
        page: query.page,
        per_page: query.per_page,
        total_items: Some(total_items),
        total_folders: Some(total_folders),
        total_objects: Some(total_objects),
        total_pages,
        has_prev: query.page > 1 && total_pages > 1,
        has_next: query.page < total_pages,
        mode: PaginationMode::Indexed,
        truncated: false,
        pages,
        warning: None,
    };

    (items, pagination)
}

fn filter_and_sort_items(items: &[NavItem], query: &ListObjectsQuery) -> Vec<NavItem> {
    let search_needle = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase());

    let mut filtered: Vec<NavItem> = items
        .iter()
        .filter(|item| {
            if !query.include_folders && item.kind == NavItemKind::Folder {
                return false;
            }
            if let Some(ref needle) = search_needle
                && !item.name.to_lowercase().contains(needle)
            {
                return false;
            }
            if item.kind == NavItemKind::Folder {
                return true;
            }
            match query.media_type {
                MediaFilter::All => true,
                MediaFilter::Image => item.media_kind == MediaKind::Image,
                MediaFilter::Video => item.media_kind == MediaKind::Video,
                MediaFilter::Audio => item.media_kind == MediaKind::Audio,
                MediaFilter::Other => item.media_kind == MediaKind::Other,
            }
        })
        .cloned()
        .collect();

    filtered.sort_by(|a, b| compare_nav_items(a, b, query.sort, query.order));
    filtered
}

fn compare_nav_items(a: &NavItem, b: &NavItem, sort: SortField, order: SortOrder) -> Ordering {
    // Folders ALWAYS group before objects in Picasa & file explorers.
    match (a.kind, b.kind) {
        (NavItemKind::Folder, NavItemKind::Object) => return Ordering::Less,
        (NavItemKind::Object, NavItemKind::Folder) => return Ordering::Greater,
        _ => {}
    }

    let primary = match sort {
        SortField::Name => a
            .name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.key.cmp(&b.key)),
        SortField::Size => a.size.cmp(&b.size).then_with(|| a.key.cmp(&b.key)),
        SortField::LastModified => a
            .last_modified
            .cmp(&b.last_modified)
            .then_with(|| a.key.cmp(&b.key)),
        SortField::Type => media_kind_rank(a.media_kind)
            .cmp(&media_kind_rank(b.media_kind))
            .then_with(|| extension_of(&a.name).cmp(&extension_of(&b.name)))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())),
    };

    match order {
        SortOrder::Asc => primary,
        SortOrder::Desc => primary.reverse(),
    }
}

const fn media_kind_rank(kind: MediaKind) -> u8 {
    match kind {
        MediaKind::Folder => 0,
        MediaKind::Image => 1,
        MediaKind::Video => 2,
        MediaKind::Audio => 3,
        MediaKind::Other => 4,
    }
}

fn extension_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_lowercase())
        .unwrap_or_default()
}

fn folder_nav_item(full_prefix: &str, parent_effective_prefix: &str) -> NavItem {
    let rel = full_prefix
        .strip_prefix(parent_effective_prefix)
        .unwrap_or(full_prefix)
        .trim_end_matches('/');
    let display = if rel.is_empty() {
        full_prefix.trim_end_matches('/')
    } else {
        rel
    };

    NavItem {
        kind: NavItemKind::Folder,
        key: full_prefix.to_string(),
        name: display.to_string(),
        size: 0,
        last_modified: None,
        etag: None,
        storage_class: None,
        content_type: None,
        media_kind: MediaKind::Folder,
    }
}

fn object_nav_item(
    key: &str,
    parent_effective_prefix: &str,
    size: u64,
    last_modified: Option<DateTime<Utc>>,
    etag: Option<String>,
    storage_class: Option<String>,
) -> NavItem {
    let rel = key.strip_prefix(parent_effective_prefix).unwrap_or(key);
    let display = rel.trim_start_matches('/');
    let name = if display.is_empty() {
        key.rsplit('/').next().unwrap_or(key)
    } else {
        display
    };
    let media_kind = classify_media_kind(key, None);

    NavItem {
        kind: NavItemKind::Object,
        key: key.to_string(),
        name: name.to_string(),
        size,
        last_modified,
        etag,
        storage_class,
        content_type: None,
        media_kind,
    }
}

pub fn build_breadcrumbs(
    bucket: &str,
    root_prefix: Option<&str>,
    effective_prefix: &str,
) -> Vec<BreadcrumbItem> {
    let base_prefix = root_prefix.unwrap_or("");
    let mut crumbs = vec![BreadcrumbItem {
        label: bucket.to_string(),
        prefix: base_prefix.to_string(),
    }];

    let rel = effective_prefix
        .strip_prefix(base_prefix)
        .unwrap_or(effective_prefix)
        .trim_matches('/');
    if rel.is_empty() {
        return crumbs;
    }

    let mut acc = base_prefix.to_string();
    for seg in rel.split('/') {
        if seg.is_empty() {
            continue;
        }
        acc.push_str(seg);
        acc.push('/');
        crumbs.push(BreadcrumbItem {
            label: seg.to_string(),
            prefix: acc.clone(),
        });
    }
    crumbs
}

/// Resolves parent directory prefix for cache invalidation without collapsing `//` in object keys.
pub fn parent_prefix_for_key(key: &str) -> String {
    let trimmed = key.trim_start_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => format!("{dir}/"),
        _ => String::new(),
    }
}

pub fn strip_etag_quotes(raw: &str) -> String {
    raw.trim_matches('"').to_string()
}

pub fn aws_dt_to_chrono(dt: &aws_sdk_s3::primitives::DateTime) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp(dt.secs(), dt.subsec_nanos())
}

/// Validates key traversal safely when using `enforce_root_prefix_scope`.
pub fn validate_bucket_key_scope(
    profile: &EffectiveProfile,
    bucket: &str,
    key: &str,
) -> Result<String, AppError> {
    let (_, norm_key) = enforce_root_prefix_scope(&profile.stored, bucket, None, Some(key))?;
    norm_key.ok_or_else(|| AppError::validation("Object key is required."))
}
