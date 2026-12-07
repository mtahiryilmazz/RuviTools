use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use url::Url;

const MAX_ROUTE_ENTRIES: usize = 200;

static ROUTE_DB_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub innertube_client: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_wan_ip: Option<String>,
    #[serde(default)]
    pub success_count: u64,
    #[serde(default)]
    pub updated_at_epoch_s: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RouteCacheDb {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    routes: HashMap<String, RouteRecord>,
}

fn default_version() -> u32 {
    1
}

impl Default for RouteCacheDb {
    fn default() -> Self {
        Self {
            version: 1,
            routes: HashMap::new(),
        }
    }
}

fn now_epoch_s() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

fn extract_youtube_video_id(parsed: &Url) -> Option<String> {
    let host = parsed.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let id = parsed.path().trim_matches('/').split('/').next()?;
        if !id.is_empty() {
            return Some(id.to_string());
        }
        return None;
    }
    if host == "youtube.com" || host.ends_with(".youtube.com") {
        for (k, v) in parsed.query_pairs() {
            if k == "v" && !v.is_empty() {
                return Some(v.into_owned());
            }
        }
        let mut segs = parsed.path().trim_matches('/').split('/');
        if let (Some(kind), Some(id)) = (segs.next(), segs.next())
            && matches!(kind, "shorts" | "live" | "embed")
            && !id.is_empty()
        {
            return Some(id.to_string());
        }
    }
    None
}

fn route_keys_for_url(raw_url: &str, allow_loopback: bool) -> Vec<String> {
    let Ok(parsed) = Url::parse(raw_url) else {
        return Vec::new();
    };
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return Vec::new();
    };
    if !allow_loopback && is_loopback_host(&host) {
        return Vec::new();
    }
    let mut keys = Vec::with_capacity(2);
    if let Some(vid) = extract_youtube_video_id(&parsed) {
        keys.push(format!("yt:{vid}"));
        keys.push("host:youtube.com".to_string());
    } else if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtu.be" {
        keys.push("host:youtube.com".to_string());
    } else {
        keys.push(format!("host:{host}"));
    }
    keys
}

fn resolve_cache_path() -> Option<(PathBuf, bool)> {
    if let Ok(explicit) = std::env::var("RUVID_ROUTE_CACHE_PATH")
        && !explicit.trim().is_empty()
    {
        return Some((PathBuf::from(explicit), true));
    }
    #[cfg(windows)]
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return Some((
            PathBuf::from(local).join("RuviTube").join("route_cache.json"),
            false,
        ));
    }
    let proj = directories::ProjectDirs::from("com", "ruvitools", "ruvid")?;
    Some((proj.config_dir().join("route_cache.json"), false))
}

fn load_db_at(path: &Path) -> RouteCacheDb {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return RouteCacheDb::default();
    };
    serde_json::from_str::<RouteCacheDb>(&raw).unwrap_or_default()
}

fn save_db_at(path: &Path, db: &mut RouteCacheDb) {
    if db.routes.len() > MAX_ROUTE_ENTRIES {
        let mut entries: Vec<(String, u64)> = db
            .routes
            .iter()
            .map(|(k, v)| (k.clone(), v.updated_at_epoch_s))
            .collect();
        entries.sort_by_key(|(_, ts)| *ts);
        let to_remove = db.routes.len().saturating_sub(MAX_ROUTE_ENTRIES);
        for (k, _) in entries.into_iter().take(to_remove) {
            db.routes.remove(&k);
        }
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_string_pretty(db) else {
        return;
    };
    let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
    if std::fs::write(&tmp, json.as_bytes()).is_ok()
        && std::fs::rename(&tmp, path).is_err()
    {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::rename(&tmp, path);
    }
    let _ = std::fs::remove_file(&tmp);
}

pub fn lookup_route_at(path: &Path, raw_url: &str, allow_loopback: bool) -> Option<RouteRecord> {
    let keys = route_keys_for_url(raw_url, allow_loopback);
    if keys.is_empty() {
        return None;
    }
    let _guard = ROUTE_DB_LOCK.lock().ok()?;
    let db = load_db_at(path);
    for k in keys {
        if let Some(rec) = db.routes.get(&k) {
            return Some(rec.clone());
        }
    }
    None
}

pub fn record_success_at(
    path: &Path,
    raw_url: &str,
    innertube_client: Option<&str>,
    local_wan_ip: Option<&str>,
    allow_loopback: bool,
) {
    let keys = route_keys_for_url(raw_url, allow_loopback);
    if keys.is_empty() {
        return;
    }
    let Ok(_guard) = ROUTE_DB_LOCK.lock() else {
        return;
    };
    let mut db = load_db_at(path);
    let now = now_epoch_s();
    for k in keys {
        let entry = db.routes.entry(k).or_insert(RouteRecord {
            innertube_client: None,
            local_wan_ip: None,
            success_count: 0,
            updated_at_epoch_s: now,
        });
        if let Some(c) = innertube_client.filter(|s| !s.trim().is_empty()) {
            entry.innertube_client = Some(c.to_string());
        }
        if let Some(ip) = local_wan_ip.filter(|s| !s.trim().is_empty()) {
            entry.local_wan_ip = Some(ip.to_string());
        }
        entry.success_count = entry.success_count.saturating_add(1);
        entry.updated_at_epoch_s = now;
    }
    save_db_at(path, &mut db);
}

pub fn lookup_route(raw_url: &str) -> Option<RouteRecord> {
    let (path, allow_loopback) = resolve_cache_path()?;
    lookup_route_at(&path, raw_url, allow_loopback)
}

pub fn record_success(
    raw_url: &str,
    innertube_client: Option<&str>,
    local_wan_ip: Option<&str>,
) {
    if let Some((path, allow_loopback)) = resolve_cache_path() {
        record_success_at(&path, raw_url, innertube_client, local_wan_ip, allow_loopback);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_cache_persists_prioritizes_video_falls_back_to_host_and_bounds_size() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("route_cache.json");

        record_success_at(
            &db_path,
            "https://www.youtube.com/watch?v=vidA123",
            Some("IOS"),
            Some("192.168.50.99"),
            false,
        );
        let rec_exact = lookup_route_at(&db_path, "https://www.youtube.com/watch?v=vidA123", false)
            .expect("exact video route");
        assert_eq!(rec_exact.innertube_client.as_deref(), Some("IOS"));
        assert_eq!(rec_exact.local_wan_ip.as_deref(), Some("192.168.50.99"));
        assert_eq!(rec_exact.success_count, 1);

        // New video on same YouTube host falls back to host:youtube.com
        let rec_host = lookup_route_at(&db_path, "https://www.youtube.com/watch?v=vidB456", false)
            .expect("host fallback");
        assert_eq!(rec_host.innertube_client.as_deref(), Some("IOS"));

        // Video-specific entry overrides host-level entry
        record_success_at(
            &db_path,
            "https://www.youtube.com/watch?v=vidB456",
            Some("ANDROID"),
            None,
            false,
        );
        let rec_b = lookup_route_at(&db_path, "https://www.youtube.com/watch?v=vidB456", false)
            .expect("vidB override");
        assert_eq!(rec_b.innertube_client.as_deref(), Some("ANDROID"));

        // Loopback ignored when allow_loopback = false
        record_success_at(
            &db_path,
            "http://127.0.0.1:8080/video.mp4",
            Some("IOS"),
            None,
            false,
        );
        assert!(lookup_route_at(&db_path, "http://127.0.0.1:8080/video.mp4", false).is_none());

        // Eviction bound at MAX_ROUTE_ENTRIES (200)
        for i in 0..210 {
            record_success_at(
                &db_path,
                &format!("https://cdn{i}.example.org/file.mp4"),
                None,
                Some("10.0.0.1"),
                false,
            );
        }
        let db = load_db_at(&db_path);
        assert!(db.routes.len() <= MAX_ROUTE_ENTRIES);
    }
}
