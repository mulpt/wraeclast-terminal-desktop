use axum::{
    body::Body,
    extract::{Query, State},
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::Response,
    routing::{get, post},
    Router,
};
use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
const USER_AGENT: &str = "WraeclastTerminal-LocalCompanion/1.3 (native desktop app)";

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

pub struct ServerState {
    client: reqwest::Client,
    cache_dir: PathBuf,
    icon_cache_dir: PathBuf,
    port: u16,
    started_at: String,
    mem_cache: RwLock<HashMap<String, CacheEntry>>,
    diagnostics: RwLock<BTreeMap<String, DiagRecord>>,
    poe_sess: RwLock<String>, // RAM ONLY — never written to disk
    t2_throttle: AsyncMutex<u128>,
    cache_hits: AtomicU64,
}

impl ServerState {
    pub fn clear_mem_cache(&self) {
        if let Ok(mut guard) = self.mem_cache.write() {
            guard.clear();
        }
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

    // 1. Fresh in-memory cache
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

    // 2. Fresh disk cache (trade2/data/stats, trade2/data/items)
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

    // 3. Live upstream request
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

    // 1. Disk cache check (30-day TTL for hits, 10-min TTL for misses)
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

    // 2. Resolve image URL from poe2wiki.net MediaWiki API -> poe2db.tw fallback
    let wiki_name = clean_name.replace(' ', "_");
    let mut candidate_urls: Vec<String> = Vec::new();

    // Strategy A: Direct File:_inventory_icon.png / File:.png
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

    // Strategy B: Page images lookup on poe2wiki.net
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

    // Strategy C: Direct Special:FilePath redirect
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

    // Strategy D: poe2db.tw fallback scrape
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
// Route handlers
// ------------------------------------------------------------------
async fn serve_html() -> Response {
    build_response(
        200,
        EMBEDDED_HTML.to_vec(),
        "text/html; charset=utf-8",
        &[],
    )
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
    json_response(
        200,
        json!({
            "ok": true,
            "server": "Wraeclast Terminal Native Companion",
            "version": "1.3.0-tauri",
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
        r"^https://(www\.)?(pathofexile\.com/trade2|poe\.ninja/poe2|poe2scout\.com)/",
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

pub fn start_embedded_server(cache_dir: PathBuf) -> (u16, Arc<ServerState>) {
    // Bind synchronously first on 127.0.0.1:47821..47830 (or random free port fallback)
    // so localStorage origin stays stable and the port is ready before WebView loads.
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
    let state = Arc::new(ServerState {
        client,
        cache_dir,
        icon_cache_dir,
        port,
        started_at: utc_now_iso(),
        mem_cache: RwLock::new(HashMap::new()),
        diagnostics: RwLock::new(BTreeMap::new()),
        poe_sess: RwLock::new(String::new()),
        t2_throttle: AsyncMutex::new(0),
        cache_hits: AtomicU64::new(0),
    });

    let router_state = state.clone();
    tauri::async_runtime::spawn(async move {
        let app = Router::new()
            .route("/", get(serve_html))
            .route("/wraeclast-terminal.html", get(serve_html))
            .route("/favicon.ico", get(serve_favicon))
            .route("/api/health", get(api_health))
            .route("/api/diagnostics", get(api_diagnostics))
            .route("/api/clear-cache", post(api_clear_cache))
            .route("/api/session", post(api_session))
            .route("/api/clipboard", get(api_clipboard))
            .route("/api/open-url", post(api_open_url))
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
            .route("/api/trade2/search", post(api_trade2_search))
            .route("/api/trade2/fetch", get(api_trade2_fetch))
            .with_state(router_state);

        let listener = tokio::net::TcpListener::from_std(std_listener)
            .expect("tokio TcpListener::from_std");
        let _ = axum::serve(listener, app).await;
    });

    (port, state)
}
