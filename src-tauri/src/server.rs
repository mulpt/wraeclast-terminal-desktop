fn generate_api_token() -> String {
    let mut buf = [0u8; 24];
    getrandom::getrandom(&mut buf).expect("failed to generate random API token");
    buf.iter().map(|b| format!("{:02x}", b)).collect()
}

use axum::{
    body::Body,
    extract::{Query, Request, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::Response,
    routing::{get, post},
    Router,
};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    net::TcpListener as StdTcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Mutex as AsyncMutex;

const EMBEDDED_HTML: &[u8] = include_bytes!("../../ui/wraeclast-terminal.html");
const OTA_OVERLAY_SNIPPET: &str = include_str!("ota_overlay.html");
const EMBEDDED_APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_OTA_MANIFEST_URL: &str =
    "https://raw.githubusercontent.com/mulpt/wraeclast-updates/main/version.json";
const USER_AGENT: &str = "WraeclastTerminal-LocalCompanion/1.4 (native desktop + OTA)";

const ALLOWED_NINJA_TYPES: &[&str] = &[
    "Currency",
    "Fragments",
    "Abyss",
    "UncutGems",
    "LineageSupportGems",
    "Essences",
    "SoulCores",
    "Idols",
    "Runes",
    "Ritual",
    "Expedition",
    "Delirium",
    "Breach",
    "Verisium",
    "Forgemarks",
];

const ALLOWED_NINJA_ITEM_TYPES: &[&str] = &[
    "UniqueWeapons",
    "UniqueArmours",
    "UniqueAccessories",
    "UniqueFlasks",
    "UniqueCharms",
    "UniqueJewels",
    "UniqueSanctumRelics",
    "UniqueTablets",
    "PrecursorTablets",
];

#[derive(Clone)]
struct CacheEntry {
    bytes: Vec<u8>,
    content_type: String,
    etag: String,
    status: u16,
    expires: u64,
    rate_limit: String,
    retry_after: String,
    from_cache: bool,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DiagRecord {
    key: String,
    url: String,
    status: u16,
    ok: bool,
    bytes: usize,
    cached: bool,
    updated: String,
    note: String,
    rate_limit: String,
    retry_after: String,
    sample: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OtaConfig {
    manifest_url: String,
    #[serde(default)]
    auth_token: String,
}

impl Default for OtaConfig {
    fn default() -> Self {
        Self {
            manifest_url: DEFAULT_OTA_MANIFEST_URL.to_string(),
            auth_token: String::new(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct OtaMeta {
    version: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    notes: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    source_url: String,
}

#[derive(Clone, Deserialize)]
struct RemoteManifest {
    version: String,
    url: String,
    #[serde(default)]
    sha256: String,
    #[serde(default)]
    notes: String,
}

#[derive(Clone, Default)]
struct OtaCheckSnapshot {
    latest_version: String,
    latest_url: String,
    latest_sha256: String,
    latest_notes: String,
    last_checked_at: String,
    last_error: String,
}

pub struct ServerState {
    client: reqwest::Client,
    cache_dir: PathBuf,
    icon_cache_dir: PathBuf,
    ota_dir: PathBuf,
    port: u16,
    api_token: String,
    started_at: String,
    mem_cache: RwLock<HashMap<String, CacheEntry>>,
    diagnostics: RwLock<BTreeMap<String, DiagRecord>>,
    poe_sess: RwLock<String>, // RAM ONLY — never written to disk
    ota_config: RwLock<OtaConfig>,
    ota_check: RwLock<OtaCheckSnapshot>,
    t2_throttle: AsyncMutex<u128>,
    cache_hits: AtomicU64,
}

impl ServerState {
    pub fn clear_mem_cache(&self) {
        if let Ok(mut guard) = self.mem_cache.write() {
            guard.clear();
        }
    }

    pub fn rollback_ota_sync(&self) {
        let _ = std::fs::remove_file(self.ota_dir.join("wraeclast-terminal.html"));
        let _ = std::fs::remove_file(self.ota_dir.join("meta.json"));
    }
}

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn utc_now_iso() -> String {
    Utc::now().to_rfc3339()
}

fn platform_label() -> String {
    format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
}

fn text_sample(data: &[u8], max_len: usize) -> String {
    if data.is_empty() {
        return String::new();
    }
    let slice = &data[..data.len().min(max_len)];
    String::from_utf8_lossy(slice).into_owned()
}

fn parse_semver(v: &str) -> Vec<u64> {
    let trimmed = v.trim().trim_start_matches(['v', 'V']);
    trimmed
        .split('.')
        .map(|seg| {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u64>().unwrap_or(0)
        })
        .collect()
}

fn is_version_newer(candidate: &str, current: &str) -> bool {
    let a = parse_semver(candidate);
    let b = parse_semver(current);
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let av = *a.get(i).unwrap_or(&0);
        let bv = *b.get(i).unwrap_or(&0);
        if av != bv {
            return av > bv;
        }
    }
    false
}

fn is_version_gte(candidate: &str, baseline: &str) -> bool {
    !is_version_newer(baseline, candidate)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

fn append_cache_buster(url: &str) -> String {
    let sep = if url.contains('?') { '&' } else { '?' };
    format!("{}{}cb={}", url, sep, unix_secs())
}

fn read_ota_meta_sync(ota_dir: &Path) -> Option<OtaMeta> {
    let html_fp = ota_dir.join("wraeclast-terminal.html");
    let meta_fp = ota_dir.join("meta.json");
    if !html_fp.exists() || !meta_fp.exists() {
        return None;
    }
    let raw = std::fs::read_to_string(&meta_fp).ok()?;
    let meta: OtaMeta = serde_json::from_str(&raw).ok()?;
    // Only use OTA copy if its version is >= the embedded binary version
    if is_version_gte(&meta.version, EMBEDDED_APP_VERSION) {
        Some(meta)
    } else {
        None
    }
}

fn load_ota_config_sync(ota_dir: &Path) -> OtaConfig {
    let cfg_fp = ota_dir.join("config.json");
    if let Ok(raw) = std::fs::read_to_string(&cfg_fp) {
        if let Ok(mut cfg) = serde_json::from_str::<OtaConfig>(&raw) {
            cfg.manifest_url = DEFAULT_OTA_MANIFEST_URL.to_string();
            return cfg;
        }
    }
    OtaConfig::default()
}

fn inject_ota_overlay(raw_html: &[u8], token: &str) -> Vec<u8> {
    let html = String::from_utf8_lossy(raw_html);
    let token_script = format!(
        r#"<script id="wt-api-token">
window.__WCT_API_TOKEN__ = "{}";
(function(){{
  var origFetch = window.fetch;
  window.fetch = function(input, init) {{
    var url = typeof input === "string" ? input : (input && input.url) || "";
    if (window.__WCT_API_TOKEN__ && (url.indexOf("/api/") === 0 || url.indexOf(location.origin + "/api/") === 0)) {{
      init = Object.assign({{}}, init);
      var h = new Headers(init.headers || {{}});
      h.set("X-WCT-Token", window.__WCT_API_TOKEN__);
      init.headers = h;
    }}
    return origFetch.call(this, input, init);
  }};
}})();
</script>"#,
        token
    );

    let lower = html.to_ascii_lowercase();
    let with_token = if let Some(head_pos) = lower.find("</head>") {
        let mut s = String::with_capacity(html.len() + token_script.len() + 4);
        s.push_str(&html[..head_pos]);
        s.push('\n');
        s.push_str(&token_script);
        s.push('\n');
        s.push_str(&html[head_pos..]);
        s
    } else {
        format!("{}\n{}", token_script, html)
    };

    let lower2 = with_token.to_ascii_lowercase();
    if let Some(pos) = lower2.rfind("</body>") {
        let mut out = String::with_capacity(with_token.len() + OTA_OVERLAY_SNIPPET.len() + 16);
        out.push_str(&with_token[..pos]);
        out.push('\n');
        out.push_str(OTA_OVERLAY_SNIPPET);
        out.push('\n');
        out.push_str(&with_token[pos..]);
        out.into_bytes()
    } else {
        format!("{}\n{}", with_token, OTA_OVERLAY_SNIPPET).into_bytes()
    }
}

fn build_ota_status_json(state: &ServerState) -> Value {
    let cfg = state
        .ota_config
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let check = state
        .ota_check
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();
    let ota_meta = read_ota_meta_sync(&state.ota_dir);

    let (active_version, source, ota_updated_at, ota_notes) = match ota_meta {
        Some(m) => (m.version, "ota", m.updated_at, m.notes),
        None => (
            EMBEDDED_APP_VERSION.to_string(),
            "embedded",
            String::new(),
            String::new(),
        ),
    };

    let update_available =
        !check.latest_version.is_empty() && is_version_newer(&check.latest_version, &active_version);

    json!({
        "ok": true,
        "appVersion": EMBEDDED_APP_VERSION,
        "activeVersion": active_version,
        "source": source,
        "manifestUrl": cfg.manifest_url,
        "hasAuthToken": !cfg.auth_token.is_empty(),
        "otaUpdatedAt": ota_updated_at,
        "otaNotes": ota_notes,
        "updateAvailable": update_available,
        "latestVersion": check.latest_version,
        "latestNotes": check.latest_notes,
        "latestUrl": check.latest_url,
        "lastCheckedAt": check.last_checked_at,
        "lastError": check.last_error,
    })
}

fn build_response(
    status: u16,
    body: Vec<u8>,
    content_type: &str,
    extra_headers: &[(&str, &str)],
) -> Response {
    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(content_type) {
        headers.insert(header::CONTENT_TYPE, v);
    }
    let has_cc = extra_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("cache-control"));
    if !has_cc {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    for (k, v) in extra_headers {
        if !v.is_empty() {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(v),
            ) {
                headers.insert(hn, hv);
            }
        }
    }

    let sc = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = sc;
    *resp.headers_mut() = headers;
    resp
}

fn json_response(status: u16, val: Value) -> Response {
    let body = serde_json::to_vec(&val).unwrap_or_else(|_| b"{}".to_vec());
    build_response(status, body, "application/json; charset=utf-8", &[])
}

fn record_diag(
    state: &ServerState,
    key: &str,
    url: &str,
    status: u16,
    ok: bool,
    byte_len: usize,
    from_cache: bool,
    note: &str,
    rate_limit: &str,
    retry_after: &str,
    sample: String,
) {
    if let Ok(mut guard) = state.diagnostics.write() {
        guard.insert(
            key.to_string(),
            DiagRecord {
                key: key.to_string(),
                url: url.to_string(),
                status,
                ok,
                bytes: byte_len,
                cached: from_cache,
                updated: utc_now_iso(),
                note: note.to_string(),
                rate_limit: rate_limit.to_string(),
                retry_after: retry_after.to_string(),
                sample,
            },
        );
    }
}

fn should_send_poe_cookie(url: &str, use_poe_cookie: bool, poe_sess: &str) -> bool {
    if !use_poe_cookie || poe_sess.is_empty() {
        return false;
    }
    if let Ok(parsed) = reqwest::Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let h = host.to_ascii_lowercase();
            return h == "pathofexile.com" || h.ends_with(".pathofexile.com");
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn invoke_upstream(
    state: &ServerState,
    diag_key: &str,
    url: &str,
    method: &str,
    body: Option<&str>,
    ttl_seconds: u64,
    use_cache: bool,
    use_poe_cookie: bool,
    disk_cache_file: Option<&Path>,
    disk_ttl_seconds: u64,
    timeout_secs: u64,
) -> CacheEntry {
    let now = unix_secs();

    if use_cache && method == "GET" {
        let cached = state
            .mem_cache
            .read()
            .ok()
            .and_then(|g| g.get(url).cloned())
            .filter(|e| now < e.expires);

        if let Some(mut entry) = cached {
            state.cache_hits.fetch_add(1, Ordering::Relaxed);
            entry.from_cache = true;
            record_diag(
                state,
                diag_key,
                url,
                entry.status,
                (200..300).contains(&entry.status),
                entry.bytes.len(),
                true,
                "Memory cache hit",
                &entry.rate_limit,
                &entry.retry_after,
                text_sample(&entry.bytes, 1200),
            );
            return entry;
        }
    }

    if let (Some(fp), true) = (disk_cache_file, method == "GET" && disk_ttl_seconds > 0) {
        if let Ok(meta) = tokio::fs::metadata(fp).await {
            if let Ok(mtime) = meta.modified() {
                if let Ok(age) = SystemTime::now().duration_since(mtime) {
                    let age_sec = age.as_secs();
                    if age_sec < disk_ttl_seconds {
                        if let Ok(d_bytes) = tokio::fs::read(fp).await {
                            let rem = disk_ttl_seconds.saturating_sub(age_sec);
                            let entry = CacheEntry {
                                bytes: d_bytes,
                                content_type: "application/json; charset=utf-8".to_string(),
                                etag: String::new(),
                                status: 200,
                                expires: now + ttl_seconds.min(rem),
                                rate_limit: String::new(),
                                retry_after: String::new(),
                                from_cache: true,
                            };
                            if let Ok(mut g) = state.mem_cache.write() {
                                g.insert(url.to_string(), entry.clone());
                            }
                            state.cache_hits.fetch_add(1, Ordering::Relaxed);
                            record_diag(
                                state,
                                diag_key,
                                url,
                                200,
                                true,
                                entry.bytes.len(),
                                true,
                                &format!("Disk cache ({}s old)", age_sec),
                                "",
                                "",
                                text_sample(&entry.bytes, 1200),
                            );
                            return entry;
                        }
                    }
                }
            }
        }
    }

    let old_entry = state
        .mem_cache
        .read()
        .ok()
        .and_then(|g| g.get(url).cloned());
    let prev_etag = if use_cache && method == "GET" {
        old_entry
            .as_ref()
            .map(|e| e.etag.clone())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let poe_sess = state
        .poe_sess
        .read()
        .map(|s| s.clone())
        .unwrap_or_default();

    let mut req = if method == "POST" {
        state.client.post(url)
    } else {
        state.client.get(url)
    };
    req = req
        .timeout(Duration::from_secs(timeout_secs))
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/json, text/plain, */*");

    if !prev_etag.is_empty() {
        req = req.header("If-None-Match", &prev_etag);
    }
    if should_send_poe_cookie(url, use_poe_cookie, &poe_sess) {
        let clean = poe_sess.replace(['\r', '\n', ';'], "");
        req = req.header("Cookie", format!("POESESSID={}", clean));
    }
    if method == "POST" {
        if let Some(b) = body {
            req = req
                .header("Content-Type", "application/json; charset=utf-8")
                .body(b.to_string());
        }
    }

    let (status, resp_bytes, ctype, etag, rate_limit, retry_after, note) = match req.send().await {
        Ok(resp) => {
            let st = resp.status().as_u16();
            let rl = resp
                .headers()
                .get("x-rate-limit-ip-state")
                .or_else(|| resp.headers().get("x-rate-limit-account-state"))
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let ra = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();

            if st == 304 {
                if let Some(mut old) = old_entry {
                    old.expires = now + ttl_seconds;
                    old.from_cache = true;
                    if let Ok(mut g) = state.mem_cache.write() {
                        g.insert(url.to_string(), old.clone());
                    }
                    record_diag(
                        state,
                        diag_key,
                        url,
                        304,
                        true,
                        old.bytes.len(),
                        true,
                        "304 Not Modified (ETag fresh)",
                        &rl,
                        "",
                        text_sample(&old.bytes, 1200),
                    );
                    return old;
                }
            }

            let ct = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("application/json; charset=utf-8")
                .to_string();
            let et = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();

            let data = resp
                .bytes()
                .await
                .map(|b| b.to_vec())
                .unwrap_or_default();
            let n = if (200..300).contains(&st) {
                "Live fetch OK".to_string()
            } else {
                format!("Upstream HTTP {}", st)
            };
            (st, data, ct, et, rl, ra, n)
        }
        Err(err) => {
            let msg = err.to_string();
            let err_body = serde_json::to_vec(&json!({ "error": msg, "url": url }))
                .unwrap_or_else(|_| b"{}".to_vec());
            (
                502,
                err_body,
                "application/json; charset=utf-8".to_string(),
                String::new(),
                String::new(),
                String::new(),
                format!("Network error: {}", msg),
            )
        }
    };

    let ok = (200..300).contains(&status);
    let entry = CacheEntry {
        bytes: resp_bytes,
        content_type: ctype,
        etag,
        status,
        expires: now + ttl_seconds,
        rate_limit: rate_limit.clone(),
        retry_after: retry_after.clone(),
        from_cache: false,
    };

    if ok && use_cache && method == "GET" {
        if let Ok(mut g) = state.mem_cache.write() {
            g.insert(url.to_string(), entry.clone());
        }
        if let Some(fp) = disk_cache_file {
            let _ = tokio::fs::create_dir_all(&state.cache_dir).await;
            let _ = tokio::fs::write(fp, &entry.bytes).await;
        }
    }

    record_diag(
        state,
        diag_key,
        url,
        status,
        ok,
        entry.bytes.len(),
        false,
        &note,
        &rate_limit,
        &retry_after,
        text_sample(&entry.bytes, 1200),
    );
    entry
}

async fn enforce_trade2_throttle(state: &ServerState) {
    let mut last = state.t2_throttle.lock().await;
    let now = unix_ms();
    let elapsed = now.saturating_sub(*last);
    if elapsed < 2000 {
        tokio::time::sleep(Duration::from_millis((2000 - elapsed) as u64)).await;
    }
    *last = unix_ms();
}

// ------------------------------------------------------------------
// OTA Update endpoints (/api/ota/*)
// ------------------------------------------------------------------
async fn fetch_remote_manifest(
    state: &ServerState,
    cfg: &OtaConfig,
) -> Result<RemoteManifest, String> {
    if !cfg.manifest_url.starts_with("https://") {
        return Err("Manifest URL must start with https://".to_string());
    }
    let fetch_url = append_cache_buster(&cfg.manifest_url);
    let mut req = state
        .client
        .get(&fetch_url)
        .timeout(Duration::from_secs(12))
        .header("User-Agent", USER_AGENT)
        .header("Cache-Control", "no-cache")
        .header("Accept", "application/json, text/plain, */*");
    if !cfg.auth_token.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", cfg.auth_token));
    }

    let resp = req.send().await.map_err(|e| format!("Network error: {}", e))?;
    let status = resp.status().as_u16();
    if status != 200 {
        return Err(format!("Manifest returned HTTP {} (check URL or repo visibility)", status));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Read error: {}", e))?;
    let manifest: RemoteManifest =
        serde_json::from_slice(&bytes).map_err(|e| format!("Invalid version.json: {}", e))?;

    if manifest.version.trim().is_empty() {
        return Err("Manifest is missing 'version'".to_string());
    }
    if !manifest.url.trim().starts_with("https://") {
        return Err("Manifest 'url' must start with https://".to_string());
    }
    Ok(manifest)
}

async fn api_ota_status(State(state): State<Arc<ServerState>>) -> Response {
    json_response(200, build_ota_status_json(&state))
}

async fn api_ota_check(State(state): State<Arc<ServerState>>) -> Response {
    let cfg = state
        .ota_config
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    let now_iso = utc_now_iso();
    match fetch_remote_manifest(&state, &cfg).await {
        Ok(manifest) => {
            if let Ok(mut g) = state.ota_check.write() {
                g.latest_version = manifest.version.trim().to_string();
                g.latest_url = manifest.url.trim().to_string();
                g.latest_sha256 = manifest.sha256.trim().to_ascii_lowercase();
                g.latest_notes = manifest.notes.trim().to_string();
                g.last_checked_at = now_iso;
                g.last_error.clear();
            }
            record_diag(
                &state,
                "ota:manifest",
                &cfg.manifest_url,
                200,
                true,
                0,
                false,
                "OTA manifest checked",
                "",
                "",
                String::new(),
            );
        }
        Err(err) => {
            if let Ok(mut g) = state.ota_check.write() {
                g.last_checked_at = now_iso;
                g.last_error = err.clone();
            }
            record_diag(
                &state,
                "ota:manifest",
                &cfg.manifest_url,
                502,
                false,
                0,
                false,
                &err,
                "",
                "",
                String::new(),
            );
        }
    }

    json_response(200, build_ota_status_json(&state))
}

async fn api_ota_apply(State(state): State<Arc<ServerState>>) -> Response {
    let cfg = state
        .ota_config
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    let manifest = match fetch_remote_manifest(&state, &cfg).await {
        Ok(m) => m,
        Err(e) => return json_response(502, json!({ "ok": false, "error": e })),
    };

    let dl_url = append_cache_buster(manifest.url.trim());
    let mut req = state
        .client
        .get(&dl_url)
        .timeout(Duration::from_secs(25))
        .header("User-Agent", USER_AGENT)
        .header("Cache-Control", "no-cache");
    if !cfg.auth_token.is_empty() {
        req = req.header("Authorization", format!("Bearer {}", cfg.auth_token));
    }

    let resp = match req.send().await {
        Ok(r) => r,
        Err(e) => {
            return json_response(
                502,
                json!({ "ok": false, "error": format!("Download failed: {}", e) }),
            )
        }
    };
    if resp.status().as_u16() != 200 {
        return json_response(
            502,
            json!({ "ok": false, "error": format!("HTML download returned HTTP {}", resp.status().as_u16()) }),
        );
    }

    let html_bytes = match resp.bytes().await {
        Ok(b) => b.to_vec(),
        Err(e) => {
            return json_response(
                502,
                json!({ "ok": false, "error": format!("Read failed: {}", e) }),
            )
        }
    };

    // Sanity validation: size bounds + HTML signature
    if html_bytes.len() < 1024 || html_bytes.len() > 15 * 1024 * 1024 {
        return json_response(
            400,
            json!({ "ok": false, "error": "Downloaded file size looks invalid (must be 1 KB – 15 MB)" }),
        );
    }
    let head_lower = text_sample(&html_bytes, 1024).to_ascii_lowercase();
    if !head_lower.contains("<!doctype html") && !head_lower.contains("<html") {
        return json_response(
            400,
            json!({ "ok": false, "error": "Downloaded file does not look like valid HTML" }),
        );
    }

    let actual_sha = sha256_hex(&html_bytes);
    let expected_sha = manifest.sha256.trim().to_ascii_lowercase();
    if !expected_sha.is_empty() && expected_sha != actual_sha {
        return json_response(
            400,
            json!({
                "ok": false,
                "error": format!("SHA-256 mismatch (expected {}, got {})", &expected_sha[..expected_sha.len().min(12)], &actual_sha[..12])
            }),
        );
    }

    if let Err(e) = tokio::fs::create_dir_all(&state.ota_dir).await {
        return json_response(
            500,
            json!({ "ok": false, "error": format!("Cannot create OTA dir: {}", e) }),
        );
    }

    let html_dest = state.ota_dir.join("wraeclast-terminal.html");
    let html_tmp = state.ota_dir.join("wraeclast-terminal.html.tmp");
    if let Err(e) = tokio::fs::write(&html_tmp, &html_bytes).await {
        return json_response(
            500,
            json!({ "ok": false, "error": format!("Write failed: {}", e) }),
        );
    }
    if tokio::fs::rename(&html_tmp, &html_dest).await.is_err() {
        if let Err(e) = tokio::fs::write(&html_dest, &html_bytes).await {
            return json_response(
                500,
                json!({ "ok": false, "error": format!("Commit failed: {}", e) }),
            );
        }
        let _ = tokio::fs::remove_file(&html_tmp).await;
    }

    let meta = OtaMeta {
        version: manifest.version.trim().to_string(),
        sha256: actual_sha,
        notes: manifest.notes.trim().to_string(),
        updated_at: utc_now_iso(),
        source_url: manifest.url.trim().to_string(),
    };
    if let Ok(meta_json) = serde_json::to_vec_pretty(&meta) {
        let _ = tokio::fs::write(state.ota_dir.join("meta.json"), meta_json).await;
    }

    if let Ok(mut g) = state.ota_check.write() {
        g.latest_version = meta.version.clone();
        g.latest_notes = meta.notes.clone();
        g.last_checked_at = utc_now_iso();
        g.last_error.clear();
    }

    json_response(
        200,
        json!({
            "ok": true,
            "installedVersion": meta.version,
            "bytes": html_bytes.len(),
            "reload": true,
        }),
    )
}

async fn api_ota_rollback(State(state): State<Arc<ServerState>>) -> Response {
    state.rollback_ota_sync();
    json_response(200, build_ota_status_json(&state))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OtaConfigUpdate {
    manifest_url: Option<String>,
    auth_token: Option<String>,
}

async fn api_ota_config(State(state): State<Arc<ServerState>>, body: String) -> Response {
    let parsed: OtaConfigUpdate = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(e) => return json_response(400, json!({ "ok": false, "error": format!("Invalid JSON: {}", e) })),
    };

    let mut next = state
        .ota_config
        .read()
        .map(|g| g.clone())
        .unwrap_or_default();

    // Manifest URL is hardcoded and cannot be overridden via /api/ota/config
    let _ = parsed.manifest_url;
    next.manifest_url = DEFAULT_OTA_MANIFEST_URL.to_string();
    if let Some(tok) = parsed.auth_token {
        next.auth_token = tok.trim().to_string();
    }

    if let Ok(mut g) = state.ota_config.write() {
        *g = next.clone();
    }
    let _ = tokio::fs::create_dir_all(&state.ota_dir).await;
    if let Ok(bytes) = serde_json::to_vec_pretty(&next) {
        let _ = tokio::fs::write(state.ota_dir.join("config.json"), bytes).await;
    }

    json_response(200, build_ota_status_json(&state))
}

// ------------------------------------------------------------------
// Item artwork lookup & 30-day disk cache (/api/item-icon)
// ------------------------------------------------------------------
fn detect_image_ext(data: &[u8]) -> Option<(&'static str, &'static str)> {
    if data.len() < 12 {
        return None;
    }
    if &data[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some((".png", "image/png"));
    }
    if &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some((".webp", "image/webp"));
    }
    if &data[..3] == b"\xff\xd8\xff" {
        return Some((".jpg", "image/jpeg"));
    }
    if &data[..6] == b"GIF87a" || &data[..6] == b"GIF89a" {
        return Some((".gif", "image/gif"));
    }
    None
}

async fn fetch_binary_url(client: &reqwest::Client, url: &str, timeout_secs: u64) -> Option<Vec<u8>> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(timeout_secs))
        .header("User-Agent", USER_AGENT)
        .header(
            "Accept",
            "image/avif,image/webp,image/png,image/*,*/*;q=0.8",
        )
        .send()
        .await
        .ok()?;
    if resp.status().as_u16() != 200 {
        return None;
    }
    resp.bytes().await.ok().map(|b| b.to_vec())
}

async fn fetch_json_quick(client: &reqwest::Client, url: &str, timeout_secs: u64) -> Option<Value> {
    let bytes = fetch_binary_url(client, url, timeout_secs).await?;
    serde_json::from_slice(&bytes).ok()
}

async fn fetch_item_icon_cached(state: &ServerState, raw_name: &str) -> Response {
    let clean_name = raw_name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if clean_name.is_empty() || clean_name.len() > 90 {
        return json_response(400, json!({ "ok": false, "error": "Invalid item name" }));
    }

    let slug: String = clean_name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string();
    let slug = if slug.is_empty() {
        "item".to_string()
    } else {
        slug
    };

    let _ = tokio::fs::create_dir_all(&state.icon_cache_dir).await;

    let ext_mimes = [
        (".png", "image/png"),
        (".webp", "image/webp"),
        (".jpg", "image/jpeg"),
        (".gif", "image/gif"),
    ];
    for (ext, mime) in ext_mimes {
        let fp = state.icon_cache_dir.join(format!("{}{}", slug, ext));
        if let Ok(meta) = tokio::fs::metadata(&fp).await {
            if let Ok(mtime) = meta.modified() {
                if let Ok(age) = SystemTime::now().duration_since(mtime) {
                    if age.as_secs() < 30 * 86400 {
                        if let Ok(bytes) = tokio::fs::read(&fp).await {
                            return build_response(
                                200,
                                bytes,
                                mime,
                                &[("Cache-Control", "public, max-age=86400")],
                            );
                        }
                    }
                }
            }
        }
    }

    let miss_fp = state.icon_cache_dir.join(format!("{}.miss", slug));
    if let Ok(meta) = tokio::fs::metadata(&miss_fp).await {
        if let Ok(mtime) = meta.modified() {
            if let Ok(age) = SystemTime::now().duration_since(mtime) {
                if age.as_secs() < 600 {
                    return json_response(404, json!({ "ok": false, "cachedMiss": true }));
                }
            }
        }
    }

    let wiki_name = clean_name.replace(' ', "_");
    let mut candidate_urls: Vec<String> = Vec::new();

    let titles_a = format!("File:{}_inventory_icon.png|File:{}.png", wiki_name, wiki_name);
    let api_a = format!(
        "https://www.poe2wiki.net/w/api.php?action=query&format=json&redirects=1&prop=imageinfo&iiprop=url&titles={}",
        urlencoding::encode(&titles_a)
    );
    if let Some(ja) = fetch_json_quick(&state.client, &api_a, 9).await {
        if let Some(pages) = ja.pointer("/query/pages").and_then(|v| v.as_object()) {
            for pg in pages.values() {
                if let Some(u) = pg.pointer("/imageinfo/0/url").and_then(|v| v.as_str()) {
                    if u.to_ascii_lowercase().contains("inventory_icon") {
                        candidate_urls.insert(0, u.to_string());
                    } else {
                        candidate_urls.push(u.to_string());
                    }
                }
            }
        }
    }

    if candidate_urls.is_empty() {
        let api_b = format!(
            "https://www.poe2wiki.net/w/api.php?action=query&format=json&redirects=1&prop=pageimages|images&pithumbsize=180&titles={}",
            urlencoding::encode(&wiki_name)
        );
        if let Some(jb) = fetch_json_quick(&state.client, &api_b, 9).await {
            let mut img_titles: Vec<String> = Vec::new();
            if let Some(pages) = jb.pointer("/query/pages").and_then(|v| v.as_object()) {
                for pg in pages.values() {
                    if let Some(thumb) = pg.pointer("/thumbnail/source").and_then(|v| v.as_str()) {
                        candidate_urls.push(thumb.to_string());
                    }
                    if let Some(imgs) = pg.get("images").and_then(|v| v.as_array()) {
                        for im in imgs {
                            if let Some(t) = im.get("title").and_then(|v| v.as_str()) {
                                let tl = t.to_ascii_lowercase();
                                if tl.contains("inventory_icon") || tl.contains("inventory icon") {
                                    img_titles.push(t.to_string());
                                }
                            }
                        }
                    }
                }
            }
            if !img_titles.is_empty() {
                let joined = img_titles.into_iter().take(3).collect::<Vec<_>>().join("|");
                let api_b2 = format!(
                    "https://www.poe2wiki.net/w/api.php?action=query&format=json&redirects=1&prop=imageinfo&iiprop=url&titles={}",
                    urlencoding::encode(&joined)
                );
                if let Some(jb2) = fetch_json_quick(&state.client, &api_b2, 8).await {
                    if let Some(pages) = jb2.pointer("/query/pages").and_then(|v| v.as_object()) {
                        for pg2 in pages.values() {
                            if let Some(u) = pg2.pointer("/imageinfo/0/url").and_then(|v| v.as_str()) {
                                candidate_urls.insert(0, u.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    candidate_urls.push(format!(
        "https://www.poe2wiki.net/wiki/Special:FilePath/{}",
        urlencoding::encode(&format!("{}_inventory_icon.png", wiki_name))
    ));

    let diag_key = format!("icon:{}", &slug[..slug.len().min(24)]);

    for img_url in &candidate_urls {
        if let Some(raw) = fetch_binary_url(&state.client, img_url, 10).await {
            if let Some((ext, mime)) = detect_image_ext(&raw) {
                let fp = state.icon_cache_dir.join(format!("{}{}", slug, ext));
                let _ = tokio::fs::write(&fp, &raw).await;
                let _ = tokio::fs::remove_file(&miss_fp).await;
                record_diag(
                    state,
                    &diag_key,
                    img_url,
                    200,
                    true,
                    raw.len(),
                    false,
                    "Item icon cached",
                    "",
                    "",
                    String::new(),
                );
                return build_response(
                    200,
                    raw,
                    mime,
                    &[("Cache-Control", "public, max-age=86400")],
                );
            }
        }
    }

    let db_url = format!("https://poe2db.tw/us/{}", urlencoding::encode(&wiki_name));
    if let Some(html_raw) = fetch_binary_url(&state.client, &db_url, 9).await {
        let html_txt = String::from_utf8_lossy(&html_raw);
        if let Ok(re) =
            Regex::new(r#"https://(?:cdn\.poe2db\.tw|web\.poecdn\.com)/[^"'\s<>]+?\.(?:webp|png)"#)
        {
            if let Some(m) = re.find(&html_txt) {
                let img_url = m.as_str();
                if let Some(raw_i) = fetch_binary_url(&state.client, img_url, 9).await {
                    if let Some((ext_i, mime_i)) = detect_image_ext(&raw_i) {
                        let fp = state.icon_cache_dir.join(format!("{}{}", slug, ext_i));
                        let _ = tokio::fs::write(&fp, &raw_i).await;
                        record_diag(
                            state,
                            &diag_key,
                            img_url,
                            200,
                            true,
                            raw_i.len(),
                            false,
                            "Item icon (poe2db)",
                            "",
                            "",
                            String::new(),
                        );
                        return build_response(
                            200,
                            raw_i,
                            mime_i,
                            &[("Cache-Control", "public, max-age=86400")],
                        );
                    }
                }
            }
        }
    }

    let _ = tokio::fs::write(&miss_fp, utc_now_iso()).await;
    json_response(404, json!({ "ok": false, "error": "Icon not found" }))
}

// ------------------------------------------------------------------
// Standard route handlers
// ------------------------------------------------------------------
async fn serve_html(State(state): State<Arc<ServerState>>) -> Response {
    let raw_bytes = if read_ota_meta_sync(&state.ota_dir).is_some() {
        let ota_fp = state.ota_dir.join("wraeclast-terminal.html");
        tokio::fs::read(&ota_fp)
            .await
            .ok()
            .filter(|b| b.len() >= 1024)
            .unwrap_or_else(|| EMBEDDED_HTML.to_vec())
    } else {
        EMBEDDED_HTML.to_vec()
    };

    let injected = inject_ota_overlay(&raw_bytes, &state.api_token);
    build_response(200, injected, "text/html; charset=utf-8", &[])
}

async fn serve_favicon() -> Response {
    build_response(204, Vec::new(), "image/x-icon", &[])
}

async fn api_health(State(state): State<Arc<ServerState>>) -> Response {
    let cache_items = state.mem_cache.read().map(|g| g.len()).unwrap_or(0);
    let has_sess = state
        .poe_sess
        .read()
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let active_ver = read_ota_meta_sync(&state.ota_dir)
        .map(|m| m.version)
        .unwrap_or_else(|| EMBEDDED_APP_VERSION.to_string());
    json_response(
        200,
        json!({
            "ok": true,
            "server": "Wraeclast Terminal Native Companion",
            "version": "1.4.0-tauri-ota",
            "uiVersion": active_ver,
            "platform": platform_label(),
            "port": state.port,
            "lanMode": false,
            "lanUrl": "",
            "startedAt": state.started_at,
            "time": utc_now_iso(),
            "pyVersion": "rust-native",
            "cacheHits": state.cache_hits.load(Ordering::Relaxed),
            "cacheItems": cache_items,
            "hasSession": has_sess,
        }),
    )
}

async fn api_diagnostics(State(state): State<Arc<ServerState>>) -> Response {
    let sources: Vec<DiagRecord> = state
        .diagnostics
        .read()
        .map(|g| g.values().cloned().collect())
        .unwrap_or_default();
    let cache_items = state.mem_cache.read().map(|g| g.len()).unwrap_or(0);
    let has_sess = state
        .poe_sess
        .read()
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    json_response(
        200,
        json!({
            "ok": true,
            "hasSession": has_sess,
            "cacheHits": state.cache_hits.load(Ordering::Relaxed),
            "cacheItems": cache_items,
            "sources": sources,
        }),
    )
}

async fn api_clear_cache(State(state): State<Arc<ServerState>>) -> Response {
    state.clear_mem_cache();
    json_response(200, json!({ "ok": true, "cleared": true }))
}

#[derive(Deserialize)]
struct SessionPayload {
    poesessid: Option<String>,
}

async fn api_session(State(state): State<Arc<ServerState>>, body: String) -> Response {
    let val = serde_json::from_str::<SessionPayload>(&body)
        .ok()
        .and_then(|p| p.poesessid)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let has_sess = !val.is_empty();
    if let Ok(mut g) = state.poe_sess.write() {
        *g = val;
    }
    json_response(200, json!({ "ok": true, "hasSession": has_sess }))
}

async fn api_clipboard() -> Response {
    let res = tokio::task::spawn_blocking(|| {
        arboard::Clipboard::new().and_then(|mut cb| cb.get_text())
    })
    .await;

    match res {
        Ok(Ok(text)) => json_response(200, json!({ "ok": true, "text": text })),
        _ => json_response(200, json!({ "ok": false, "busy": true, "text": "" })),
    }
}

#[derive(Deserialize)]
struct OpenUrlPayload {
    url: Option<String>,
}

async fn api_open_url(body: String) -> Response {
    let u = serde_json::from_str::<OpenUrlPayload>(&body)
        .ok()
        .and_then(|p| p.url)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();

    let allowed = Regex::new(
        r"^https://(www\.)?(pathofexile\.com/(trade2|forum|shop)|poe\.ninja/poe2|poe2scout\.com|mobalytics\.gg/poe-2)/",
    )
    .map(|re| re.is_match(&u))
    .unwrap_or(false);

    if allowed {
        let _ = open::that_detached(&u);
        json_response(200, json!({ "ok": true }))
    } else {
        json_response(400, json!({ "ok": false, "error": "URL not allowlisted" }))
    }
}

async fn api_ninja_leagues(State(state): State<Arc<ServerState>>) -> Response {
    let r = invoke_upstream(
        &state,
        "ninja:leagues",
        "https://poe.ninja/poe2/api/economy/leagues",
        "GET",
        None,
        900,
        true,
        false,
        None,
        0,
        15,
    )
    .await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_ninja_exchange(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let league = q.get("league").map(|s| s.as_str()).unwrap_or("");
    let ex_type = q
        .get("type")
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Currency");

    if league.is_empty() {
        return json_response(400, json!({ "error": "Missing league parameter" }));
    }
    if !ALLOWED_NINJA_TYPES.contains(&ex_type) {
        return json_response(400, json!({ "error": "Invalid exchange type" }));
    }

    let u = format!(
        "https://poe.ninja/poe2/api/economy/exchange/current/overview?league={}&type={}",
        urlencoding::encode(league),
        urlencoding::encode(ex_type)
    );
    let key = format!("ninja:exchange:{}", ex_type);
    let r = invoke_upstream(&state, &key, &u, "GET", None, 300, true, false, None, 0, 15).await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_ninja_items(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let league = q.get("league").map(|s| s.as_str()).unwrap_or("");
    let item_type = q.get("type").map(|s| s.as_str()).unwrap_or("");

    if league.is_empty() || !ALLOWED_NINJA_ITEM_TYPES.contains(&item_type) {
        return json_response(400, json!({ "error": "Invalid league or item type" }));
    }

    let u = format!(
        "https://poe.ninja/poe2/api/economy/stash/current/item/overview?league={}&type={}",
        urlencoding::encode(league),
        urlencoding::encode(item_type)
    );
    let key = format!("ninja:items:{}", item_type);
    let r = invoke_upstream(&state, &key, &u, "GET", None, 300, true, false, None, 0, 15).await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_scout_leagues(State(state): State<Arc<ServerState>>) -> Response {
    let r = invoke_upstream(
        &state,
        "scout:leagues",
        "https://api.poe2scout.com/poe2/Leagues",
        "GET",
        None,
        900,
        true,
        false,
        None,
        0,
        15,
    )
    .await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_scout_snapshot(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let league = q.get("league").map(|s| s.as_str()).unwrap_or("");
    if league.is_empty() {
        return json_response(400, json!({ "error": "Missing league parameter" }));
    }
    let u = format!(
        "https://api.poe2scout.com/poe2/Leagues/{}/ExchangeSnapshot",
        urlencoding::encode(league)
    );
    let r = invoke_upstream(
        &state,
        "scout:snapshot",
        &u,
        "GET",
        None,
        300,
        true,
        false,
        None,
        0,
        15,
    )
    .await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_scout_currencies(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let league = q.get("league").map(|s| s.as_str()).unwrap_or("");
    if league.is_empty() {
        return json_response(400, json!({ "error": "Missing league parameter" }));
    }
    let u = format!(
        "https://api.poe2scout.com/poe2/Leagues/{}/Currencies/ByCategory",
        urlencoding::encode(league)
    );
    let r = invoke_upstream(
        &state,
        "scout:currencies",
        &u,
        "GET",
        None,
        300,
        true,
        false,
        None,
        0,
        15,
    )
    .await;
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(r.status, r.bytes, &r.content_type, &[("X-WT-Cached", cached)])
}

async fn api_ggg_cx(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let req_id = q.get("id").map(|s| s.as_str()).unwrap_or("");
    if !req_id.is_empty() && req_id.chars().all(|c| c.is_ascii_digit()) {
        let u = format!("https://web.poecdn.com/api/currency-exchange/poe2/{}", req_id);
        let r = invoke_upstream(&state, "ggg:cx", &u, "GET", None, 900, true, false, None, 0, 25).await;
        let cached = if r.from_cache { "true" } else { "false" };
        return build_response(
            r.status,
            r.bytes,
            &r.content_type,
            &[("X-WT-CX-ID", req_id), ("X-WT-Cached", cached)],
        );
    }

    let base_hr = (unix_secs() / 3600) * 3600 - 3600;
    let empty_re = Regex::new(r#""markets"\s*:\s*\[\s*\]"#).ok();
    let mut best: Option<CacheEntry> = None;
    let mut used_id = String::new();

    for step in 0..4u64 {
        let cand_id = (base_hr.saturating_sub(step * 3600)).to_string();
        let u = format!("https://web.poecdn.com/api/currency-exchange/poe2/{}", cand_id);
        let r = invoke_upstream(&state, "ggg:cx", &u, "GET", None, 900, true, false, None, 0, 25).await;
        let is_good = r.status == 200
            && r.bytes.len() > 200
            && empty_re
                .as_ref()
                .map(|re| !re.is_match(&text_sample(&r.bytes, 500)))
                .unwrap_or(true);
        used_id = cand_id;
        best = Some(r);
        if is_good {
            break;
        }
    }

    let r = best.unwrap();
    let cached = if r.from_cache { "true" } else { "false" };
    build_response(
        r.status,
        r.bytes,
        &r.content_type,
        &[("X-WT-CX-ID", &used_id), ("X-WT-Cached", cached)],
    )
}

async fn api_trade2_leagues(State(state): State<Arc<ServerState>>) -> Response {
    let r = invoke_upstream(
        &state,
        "trade2:leagues",
        "https://www.pathofexile.com/api/trade2/data/leagues",
        "GET",
        None,
        900,
        true,
        true,
        None,
        0,
        15,
    )
    .await;
    build_response(r.status, r.bytes, &r.content_type, &[])
}

async fn api_trade2_stats(State(state): State<Arc<ServerState>>) -> Response {
    let disk = state.cache_dir.join("trade2_stats.json");
    let r = invoke_upstream(
        &state,
        "trade2:stats",
        "https://www.pathofexile.com/api/trade2/data/stats",
        "GET",
        None,
        21600,
        true,
        true,
        Some(&disk),
        21600,
        25,
    )
    .await;
    build_response(r.status, r.bytes, &r.content_type, &[])
}

async fn api_trade2_items(State(state): State<Arc<ServerState>>) -> Response {
    let disk = state.cache_dir.join("trade2_items.json");
    let r = invoke_upstream(
        &state,
        "trade2:items",
        "https://www.pathofexile.com/api/trade2/data/items",
        "GET",
        None,
        21600,
        true,
        true,
        Some(&disk),
        21600,
        25,
    )
    .await;
    build_response(r.status, r.bytes, &r.content_type, &[])
}

async fn api_asc_icon(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let slug = q.get("slug").map(|s| s.as_str()).unwrap_or("");
    if slug.is_empty() || slug.len() > 40 || !slug.chars().all(|c| c.is_ascii_lowercase() || c == '-') {
        return json_response(400, json!({ "error": "Invalid slug" }));
    }
    let url = format!("https://assets.poe.ninja/poe2/classes/{}.webp", slug);
    match fetch_binary_url(&state.client, &url, 10).await {
        Some(bytes) => build_response(200, bytes, "image/webp", &[]),
        None => json_response(404, json!({ "error": "Icon not found" })),
    }
}

async fn api_item_icon(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let nm = q.get("name").map(|s| s.as_str()).unwrap_or("");
    fetch_item_icon_cached(&state, nm).await
}

async fn api_trade2_search(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
    body: String,
) -> Response {
    let league = q.get("league").map(|s| s.as_str()).unwrap_or("");
    if league.is_empty() {
        return json_response(400, json!({ "error": "Missing league parameter" }));
    }
    enforce_trade2_throttle(&state).await;
    let u = format!(
        "https://www.pathofexile.com/api/trade2/search/poe2/{}",
        urlencoding::encode(league)
    );
    let r = invoke_upstream(
        &state,
        "trade2:search",
        &u,
        "POST",
        Some(&body),
        0,
        false,
        true,
        None,
        0,
        20,
    )
    .await;
    build_response(
        r.status,
        r.bytes,
        &r.content_type,
        &[
            ("X-WT-RateLimit", &r.rate_limit),
            ("X-WT-RetryAfter", &r.retry_after),
        ],
    )
}

async fn api_trade2_fetch(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let ids = q.get("ids").map(|s| s.as_str()).unwrap_or("");
    let qid = q.get("query").map(|s| s.as_str()).unwrap_or("");
    let valid_ids = !ids.is_empty()
        && ids
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ',');
    if !valid_ids {
        return json_response(400, json!({ "error": "Invalid or missing listing ids" }));
    }

    enforce_trade2_throttle(&state).await;
    let mut u = format!("https://www.pathofexile.com/api/trade2/fetch/{}?realm=poe2", ids);
    if !qid.is_empty() {
        u.push_str(&format!("&query={}", urlencoding::encode(qid)));
    }
    let r = invoke_upstream(
        &state,
        "trade2:fetch",
        &u,
        "GET",
        None,
        0,
        false,
        true,
        None,
        0,
        20,
    )
    .await;
    build_response(
        r.status,
        r.bytes,
        &r.content_type,
        &[
            ("X-WT-RateLimit", &r.rate_limit),
            ("X-WT-RetryAfter", &r.retry_after),
        ],
    )
}

async fn guard_local_api(
    State(state): State<Arc<ServerState>>,
    req: Request,
    next: Next,
) -> Response {
    let expected_host = format!("127.0.0.1:{}", state.port);
    let host_ok = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(|h| h == expected_host)
        .unwrap_or(false);
    if !host_ok {
        return json_response(403, json!({ "ok": false, "error": "Invalid Host header" }));
    }

    if let Some(origin) = req.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let expected_origin = format!("http://127.0.0.1:{}", state.port);
        if origin != expected_origin {
            return json_response(403, json!({ "ok": false, "error": "Foreign Origin rejected" }));
        }
    }

    let token_ok = req
        .headers()
        .get("x-wct-token")
        .and_then(|v| v.to_str().ok())
        .map(|t| t == state.api_token)
        .unwrap_or(false);
    if !token_ok && req.uri().path() != "/api/item-icon" && req.uri().path() != "/api/asc-icon" {
        return json_response(401, json!({ "ok": false, "error": "Missing or invalid X-WCT-Token" }));
    }

    next.run(req).await
}

pub fn start_embedded_server(cache_dir: PathBuf, data_dir: PathBuf) -> (u16, Arc<ServerState>) {
    let mut bound: Option<(u16, StdTcpListener)> = None;
    for port in 47821..=47830u16 {
        if let Ok(listener) = StdTcpListener::bind(("127.0.0.1", port)) {
            bound = Some((port, listener));
            break;
        }
    }
    let (port, std_listener) = bound.unwrap_or_else(|| {
        let listener = StdTcpListener::bind(("127.0.0.1", 0))
            .expect("failed to bind localhost port");
        let p = listener.local_addr().expect("local_addr").port();
        (p, listener)
    });
    std_listener
        .set_nonblocking(true)
        .expect("set_nonblocking");

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .gzip(true)
        .deflate(true)
        .build()
        .expect("failed to build reqwest client");

    let icon_cache_dir = cache_dir.join("icons");
    let ota_dir = data_dir.join("ota");
    let _ = std::fs::create_dir_all(&ota_dir);
    let initial_ota_cfg = load_ota_config_sync(&ota_dir);

    let state = Arc::new(ServerState {
        client,
        cache_dir,
        icon_cache_dir,
        ota_dir,
        port,
        api_token: generate_api_token(),
        started_at: utc_now_iso(),
        mem_cache: RwLock::new(HashMap::new()),
        diagnostics: RwLock::new(BTreeMap::new()),
        poe_sess: RwLock::new(String::new()),
        ota_config: RwLock::new(initial_ota_cfg),
        ota_check: RwLock::new(OtaCheckSnapshot::default()),
        t2_throttle: AsyncMutex::new(0),
        cache_hits: AtomicU64::new(0),
    });

    let router_state = state.clone();
    tauri::async_runtime::spawn(async move {
        let api_routes = Router::new()
            .route("/api/health", get(api_health))
            .route("/api/diagnostics", get(api_diagnostics))
            .route("/api/clear-cache", post(api_clear_cache))
            .route("/api/session", post(api_session))
            .route("/api/clipboard", get(api_clipboard))
            .route("/api/open-url", post(api_open_url))
            // Instant OTA UI Updater routes
            .route("/api/ota/status", get(api_ota_status))
            .route("/api/ota/check", post(api_ota_check))
            .route("/api/ota/apply", post(api_ota_apply))
            .route("/api/ota/rollback", post(api_ota_rollback))
            .route("/api/ota/config", post(api_ota_config))
            // PoE 2 Market & Trade2 proxy routes
            .route("/api/ninja/leagues", get(api_ninja_leagues))
            .route("/api/ninja/exchange", get(api_ninja_exchange))
            .route("/api/ninja/items", get(api_ninja_items))
            .route("/api/scout/leagues", get(api_scout_leagues))
            .route("/api/scout/snapshot", get(api_scout_snapshot))
            .route("/api/scout/currencies", get(api_scout_currencies))
            .route("/api/ggg/cx", get(api_ggg_cx))
            .route("/api/trade2/leagues", get(api_trade2_leagues))
            .route("/api/trade2/stats", get(api_trade2_stats))
            .route("/api/trade2/items", get(api_trade2_items))
            .route("/api/item-icon", get(api_item_icon))
            .route("/api/asc-icon", get(api_asc_icon))
            .route("/api/trade2/search", post(api_trade2_search))
            .route("/api/trade2/fetch", get(api_trade2_fetch))
            .layer(middleware::from_fn_with_state(
                router_state.clone(),
                guard_local_api,
            ));

        let app = Router::new()
            .route("/", get(serve_html))
            .route("/wraeclast-terminal.html", get(serve_html))
            .route("/favicon.ico", get(serve_favicon))
            .merge(api_routes)
            .with_state(router_state);

        let listener = tokio::net::TcpListener::from_std(std_listener)
            .expect("tokio TcpListener::from_std");
        let _ = axum::serve(listener, app).await;
    });

    (port, state)
}
