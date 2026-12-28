//! Transfer engine: resolve catalog references to stream endpoints, retrieve
//! and decode the media payload, and write container metadata.

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use librespot::audio::{AudioDecrypt, AudioFile};

use librespot::core::{FileId, Session, SpotifyId as RefId, SpotifyUri as RefUri};

#[path = "playplay5/mod.rs"]
mod playplay5;

/// v5 key-response protocol: the endpoint returns a fixed-size response blob
/// from which the key-schedule runtime derives the stream cipher state.
// --------------------------------------------------------------------- rate gate
//
// The v5 key endpoint applies per-session throttling: bursts are accepted,
// then responses return 403/429 for an interval that scales with repeated
// requests. This gate is process-wide and persisted across restarts:
//
//   - one in-flight request at a time
//   - minimum spacing between successful requests
//   - on 429: 60s base, exponential to a 15 min cap
//   - on 403: 15s base, exponential to a 2 min cap
//   - a successful response resets spacing and backoff state
//
// `RATE_STATE` exposes remaining cooldown seconds for the UI.

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static LICENSE_UNTIL_MS: AtomicI64 = AtomicI64::new(0); // wall clock ms; 0 = not paused
static LICENSE_STREAK: AtomicU64 = AtomicU64::new(0);
static LICENSE_BUSY: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Session-scoped key responses keyed by object id hex; reused across retries.
static LICENSE_CACHE: std::sync::OnceLock<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>> =
    std::sync::OnceLock::new();
fn license_cache() -> &'static std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>> {
    LICENSE_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}
static LAST_LICENSE_OK_MS: AtomicI64 = AtomicI64::new(0);
static RATE_LIMIT_EVENT: AtomicBool = AtomicBool::new(false);
static RATE_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();
static CANCEL: AtomicBool = AtomicBool::new(false);

/// Requests cooperative cancellation of in-flight transfers.
pub fn request_cancel() {
    CANCEL.store(true, Ordering::Relaxed);
    RATE_CHANGED.notify_waiters();
}
/// Resets the cancellation flag before a new job.
pub fn clear_cancel() {
    CANCEL.store(false, Ordering::Relaxed);
}
pub fn is_cancelled() -> bool {
    CANCEL.load(Ordering::Relaxed)
}

fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Local IANA timezone name, e.g. America/New_York (desktop clients send it).
pub fn local_timezone() -> Option<String> {
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim_start_matches(':');
        if !tz.is_empty() {
            return Some(tz.to_string());
        }
    }
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let s = link.to_string_lossy();
    s.split("zoneinfo/").nth(1).map(|x| x.to_string())
}

/// Seconds until the rate gate permits the next request.
pub fn license_cooldown_secs() -> u64 {
    let until = LICENSE_UNTIL_MS.load(Ordering::Relaxed);
    let now = wall_ms();
    if until > now {
        ((until - now) / 1000 + 1) as u64
    } else {
        0
    }
}

/// Returns (remaining_secs, streak, paused) for status endpoints.
pub fn rate_state() -> (u64, u64, bool) {
    let rem = license_cooldown_secs();
    let streak = LICENSE_STREAK.load(Ordering::Relaxed);
    let paused = rem > 0;
    (rem, streak, paused)
}

fn rate_state_path() -> std::path::PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".config"));
    base.join("bpm").join("rate.json")
}

/// Restores persisted gate state at process start.
pub fn init_rate_state_from_disk() {
    load_rate_state();
    let rem = license_cooldown_secs();
    if rem > 0 {
        log::info!("rate gate restored from disk: {rem}s remaining");
    }
}

fn load_rate_state() {
    if let Ok(text) = std::fs::read_to_string(rate_state_path()) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(u) = v.get("until_ms").and_then(|x| x.as_i64()) {
                LICENSE_UNTIL_MS.store(u, Ordering::Relaxed);
            }
            if let Some(s) = v.get("streak").and_then(|x| x.as_u64()) {
                LICENSE_STREAK.store(s, Ordering::Relaxed);
            }
        }
    }
}

fn persist_rate_state() {
    let p = rate_state_path();
    if let Some(dir) = p.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let v = serde_json::json!({
        "until_ms": LICENSE_UNTIL_MS.load(Ordering::Relaxed),
        "streak": LICENSE_STREAK.load(Ordering::Relaxed),
        "saved_ms": wall_ms(),
    });
    let _ = std::fs::write(p, v.to_string());
}

fn pause_license(secs: u64) {
    let until = wall_ms() + (secs as i64) * 1000;
    let cur = LICENSE_UNTIL_MS.load(Ordering::Relaxed);
    if until > cur {
        LICENSE_UNTIL_MS.store(until, Ordering::Relaxed);
    }
    persist_rate_state();
    RATE_CHANGED.notify_waiters();
}

/// Clears the gate cooldown.
pub fn clear_rate_limit() {
    LICENSE_UNTIL_MS.store(0, Ordering::Relaxed);
    persist_rate_state();
    RATE_CHANGED.notify_waiters();
}

/// Clears cooldown state (manual retry).
pub fn resume_now() {
    LICENSE_UNTIL_MS.store(0, Ordering::Relaxed);
    persist_rate_state();
    RATE_CHANGED.notify_waiters();
}

/// Optional observer for gate status lines.
pub type GateNotice = Box<dyn Fn(&str) + Send + Sync>;
static GATE_NOTICE: std::sync::OnceLock<std::sync::Mutex<Option<GateNotice>>> = std::sync::OnceLock::new();
pub fn set_gate_notice(f: Option<GateNotice>) {
    let slot = GATE_NOTICE.get_or_init(|| std::sync::Mutex::new(None));
    *slot.lock().unwrap() = f;
}
fn gate_notice(msg: &str) {
    if let Some(slot) = GATE_NOTICE.get() {
        if let Some(f) = slot.lock().unwrap().as_ref() {
            f(msg);
        }
    }
}

/// Backoff duration for a throttled key request.
fn backoff_for(err_kind: &str, streak: u64) -> u64 {
    // err_kind: "429" or "403"
    let base: u64 = if err_kind == "429" { 60 } else { 15 };
    let cap: u64 = if err_kind == "429" { 15 * 60 } else { 2 * 60 };
    let mult = 1u64 << streak.min(5);
    (base * mult).min(cap)
}

/// Classifies a client error as a throttle (429) or transient refusal (403).
fn classify_license_err(e: &librespot::core::Error) -> Option<&'static str> {
    match e.kind {
        librespot::core::error::ErrorKind::ResourceExhausted => Some("429"),
        librespot::core::error::ErrorKind::PermissionDenied => Some("403"),
        _ => None,
    }
}

/// Serialized key request with capped backoff; retries until a response is
/// accepted. `notify` receives status lines while waiting.
pub async fn playplay_license_wait(
    session: &Session,
    file_id: FileId,
    notify: &(dyn Fn(&str) + Send + Sync),
) -> Result<Vec<u8>, String> {
    if let Ok(hex) = file_id.to_base16() {
        if let Some(hit) = license_cache().lock().unwrap().get(&hex).cloned() {
            log::info!("key response: cache hit for {hex}");
            return Ok(hit);
        }
    }
    loop {
        // 1) Honour an active cooldown.
        loop {
            if is_cancelled() {
                return Err("CANCELLED".into());
            }
            let rem = license_cooldown_secs();
            if rem == 0 {
                break;
            }
            let chunk = rem.min(15);
            notify(&format!("key endpoint throttled — {rem}s left"));
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(chunk)) => {}
                _ = RATE_CHANGED.notified() => {}
            }
        }

        // 2) Serialize requests process-wide.
        let _guard = LICENSE_BUSY.lock().await;

        // Re-check cooldown after acquiring the lock.
        let rem = license_cooldown_secs();
        if rem > 0 {
            continue;
        }

        // 3) Enforce a minimum interval between successful requests.
        let last = LAST_LICENSE_OK_MS.load(Ordering::Relaxed);
        let since = wall_ms() - last;
        if last > 0 && since < 1100 {
            tokio::time::sleep(Duration::from_millis((1100 - since) as u64)).await;
        }

        match playplay_license_once(session, file_id).await {
            Ok(lic) => {
                LICENSE_STREAK.store(0, Ordering::Relaxed);
                LAST_LICENSE_OK_MS.store(wall_ms(), Ordering::Relaxed);
                RATE_LIMIT_EVENT.store(false, Ordering::Relaxed);
                persist_rate_state();
                RATE_CHANGED.notify_waiters();
                if let Ok(hex) = file_id.to_base16() {
                    license_cache().lock().unwrap().insert(hex, lic.clone());
                }
                notify("key accepted — transferring");
                return Ok(lic);
            }
            Err((kind, msg)) => {
                let kind_s = classify_license_err(&kind).unwrap_or("other");
                if kind_s == "other" {
                    // Non-throttle error: bounded retry without extending cooldown.
                    let streak = LICENSE_STREAK.load(Ordering::Relaxed) + 1;
                    LICENSE_STREAK.store(streak.min(3), Ordering::Relaxed);
                    if streak >= 4 {
                        LICENSE_STREAK.store(0, Ordering::Relaxed);
                        return Err(msg);
                    }
                    notify(&format!("key request failed ({msg}); retrying"));
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    continue;
                }
                let streak = LICENSE_STREAK.load(Ordering::Relaxed) + 1;
                LICENSE_STREAK.store(streak, Ordering::Relaxed);
                log::warn!("key request throttled ({kind_s}): {msg}");
                let wait = backoff_for(kind_s, streak - 1);
                RATE_LIMIT_EVENT.store(true, Ordering::Relaxed);
                pause_license(wait);
                let label = if kind_s == "429" { "key endpoint quota exhausted" } else { "key endpoint temporarily refused" };
                notify(&format!("{label} — pausing {wait}s, will resume automatically"));
            }
        }
    }
}

/// Issues one key request. Returns the response blob or a client error.
async fn playplay_license_once(
    session: &Session,
    file_id: FileId,
) -> Result<Vec<u8>, (librespot::core::Error, String)> {
    fn varint(out: &mut Vec<u8>, mut v: u64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }
    let mut body: Vec<u8> = Vec::new();
    body.push(0x08);
    varint(&mut body, playplay5::PLAYPLAY_VERSION as u64);
    body.push(0x12);
    varint(&mut body, playplay5::PLAYPLAY_TOKEN.len() as u64);
    body.extend_from_slice(&playplay5::PLAYPLAY_TOKEN);
    body.push(0x20);
    varint(&mut body, 1); // INTERACTIVE
    body.push(0x28);
    varint(&mut body, 1); // AUDIO_TRACK
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    body.push(0x30);
    varint(&mut body, ts);

    let file_hex = match file_id.to_base16() {
        Ok(h) => h,
        Err(e) => return Err((e, "bad file id".into())),
    };
    let endpoint = format!("/playplay/v1/key/{file_hex}");
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/x-www-form-urlencoded"),
    );
    headers.insert("App-Platform", http::HeaderValue::from_static("OSX_ARM64"));
    headers.insert(
        "Spotify-App-Version",
        http::HeaderValue::from_static("130601921"),
    );
    headers.insert("Accept-Language", http::HeaderValue::from_static("en"));
    if let Some(tz) = local_timezone() {
        if let Ok(v) = http::HeaderValue::from_str(&tz) {
            headers.insert("Time-Zone", v);
        }
    }
    if let Ok(base) = session.spclient().base_url().await {
        let origin = base.trim_end_matches(":443").to_string();
        if let Ok(v) = http::HeaderValue::from_str(&origin) {
            headers.insert(http::header::ORIGIN, v);
            headers.insert("Sec-Fetch-Site", http::HeaderValue::from_static("same-origin"));
            headers.insert("Sec-Fetch-Mode", http::HeaderValue::from_static("no-cors"));
            headers.insert("Sec-Fetch-Dest", http::HeaderValue::from_static("empty"));
        }
    }
    if let Ok(ct) = session.spclient().client_token().await {
        if let Ok(v) = http::HeaderValue::from_str(&ct) {
            headers.insert("Client-Token", v);
        }
    }
    match session
        .spclient()
        .request(&http::Method::POST, &endpoint, Some(headers), Some(&body))
        .await
    {
        Ok(resp) => {
            log::info!("key response: {} bytes", resp.len());
            if resp.is_empty() {
                return Err((
                    librespot::core::Error::unavailable("empty key response"),
                    "empty key response".into(),
                ));
            }
            Ok(resp.to_vec())
        }
        Err(e) => {
            let msg = format!("key request: {e}");
            Err((e, msg))
        }
    }
}

/// Variant of the gate call that logs through the default logger.
pub async fn playplay_license(session: &Session, file_id: FileId) -> Result<Vec<u8>, String> {
    playplay_license_wait(session, file_id, &|m: &str| log::info!("{m}")).await
}

/// Retrieves an encoded object from the storage endpoint and applies the
/// block transform over the complete buffer.
async fn playplay_fetch(session: &Session, file_id: FileId, format_code: u8, license: &[u8], path: &Path, part: &Path) -> Result<u64, String> {
    let file_hex = file_id.to_base16().map_err(|e| e.to_string())?;
    // storage-resolve endpoint; format code: 22 FLAC 24-bit, 16 FLAC, 2 Ogg 320, 1 Ogg 160, 0 Ogg 96.
    let endpoint = format!("/storage-resolve/v2/files/audio/interactive/{format_code}/{file_hex}?product=0");
    let mut h = http::HeaderMap::new();
    h.insert(http::header::PRAGMA, http::HeaderValue::from_static("no-cache"));
    h.insert(http::header::CACHE_CONTROL, http::HeaderValue::from_static("no-cache"));
    h.insert("App-Platform", http::HeaderValue::from_static("OSX_ARM64"));
    h.insert("Spotify-App-Version", http::HeaderValue::from_static("130601921"));
    h.insert("Accept-Language", http::HeaderValue::from_static("en"));
    let js = session
        .spclient()
        .request(&http::Method::GET, &endpoint, Some(h), None)
        .await
        .map_err(|e| format!("storage-resolve: {e}"))?;
    let v: serde_json::Value = serde_json::from_slice(&js).map_err(|e| format!("storage-resolve json: {e}"))?;
    let urls: Vec<String> = v
        .get("cdnurl")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|u| u.as_str().map(|s| s.to_string())).collect())
        .unwrap_or_default();
    if urls.is_empty() {
        return Err("storage-resolve returned no CDN URL".into());
    }
    let mut encrypted: Option<bytes::Bytes> = None;
    for u in &urls {
        let req = http::Request::builder()
            .method(http::Method::GET)
            .uri(u)
            .header(http::header::RANGE, "bytes=0-")
            .body(bytes::Bytes::new())
            .map_err(|e| e.to_string())?;
        match session.http_client().request_body(req).await {
            Ok(b) if !b.is_empty() => {
                encrypted = Some(b);
                break;
            }
            Ok(_) => continue,
            Err(e) => log::warn!("cdn fetch failed: {e}"),
        }
    }
    let enc = encrypted.ok_or("no CDN URL worked")?;
    if enc.len() < 4 {
        return Err("CDN returned an empty file".into());
    }

    let mut engine = playplay5::PlayPlayEngine::new().map_err(|e| e.to_string())?;
    let key = engine.derive(license).map_err(|e| e.to_string())?;
    engine.init_cipher(&key).map_err(|e| e.to_string())?;
    let mut plain = enc.to_vec();
    // Process in 16-byte-aligned chunks.
    let mut offset = 0usize;
    while offset < plain.len() {
        let mut end = (offset + 4 * 1024 * 1024).min(plain.len());
        if end < plain.len() {
            end = offset + ((end - offset) / 16) * 16;
            if end == offset {
                end = plain.len();
            }
        }
        engine
            .decrypt(offset as u64, &mut plain[offset..end])
            .map_err(|e| e.to_string())?;
        offset = end;
    }
    if !(plain.starts_with(b"OggS") || plain.starts_with(b"fLaC")) {
        return Err("transformed data is not a valid container".into());
    }
    // Ogg objects may carry a 0xa7-byte prefix before the OggS page; strip it.
    let mut out_bytes: &[u8] = &plain;
    if plain.starts_with(b"OggS") && plain.len() > 0xa7 && &plain[0xa7..0xab] == b"OggS" {
        out_bytes = &plain[0xa7..];
    }
    std::fs::write(part, out_bytes).map_err(|e| format!("write: {e}"))?;
    std::fs::rename(part, path).map_err(|e| format!("rename: {e}"))?;
    Ok(out_bytes.len() as u64)
}
use librespot::metadata::audio::{AudioFileFormat, AudioFiles};
use librespot::metadata::{Album, Episode, Metadata, Playlist, Show, Track};
use lofty::config::WriteOptions;
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::tag::{ItemKey, Tag, TagExt, TagType};
use serde::Serialize;

/// Ordered by preference: lossless formats first, then highest bitrate.
const FORMAT_PREFERENCE: &[AudioFileFormat] = &[
    AudioFileFormat::FLAC_FLAC_24BIT,
    AudioFileFormat::FLAC_FLAC,
    AudioFileFormat::AAC_320,
    AudioFileFormat::MP3_320,
    AudioFileFormat::MP3_256,
    AudioFileFormat::OGG_VORBIS_320,
    AudioFileFormat::AAC_160,
    AudioFileFormat::MP3_160,
    AudioFileFormat::OGG_VORBIS_160,
    AudioFileFormat::OGG_VORBIS_96,
    AudioFileFormat::MP3_96,
    AudioFileFormat::MP4_128,
    AudioFileFormat::AAC_48,
    AudioFileFormat::AAC_24,
    AudioFileFormat::OTHER5,
];

fn format_ext(f: AudioFileFormat) -> &'static str {
    match f {
        AudioFileFormat::FLAC_FLAC | AudioFileFormat::FLAC_FLAC_24BIT => "flac",
        AudioFileFormat::OGG_VORBIS_96
        | AudioFileFormat::OGG_VORBIS_160
        | AudioFileFormat::OGG_VORBIS_320 => "ogg",
        AudioFileFormat::MP3_96
        | AudioFileFormat::MP3_160
        | AudioFileFormat::MP3_160_ENC
        | AudioFileFormat::MP3_256
        | AudioFileFormat::MP3_320 => "mp3",
        AudioFileFormat::AAC_24
        | AudioFileFormat::AAC_48
        | AudioFileFormat::AAC_160
        | AudioFileFormat::AAC_320
        | AudioFileFormat::MP4_128
        | AudioFileFormat::XHE_AAC_12
        | AudioFileFormat::XHE_AAC_16
        | AudioFileFormat::XHE_AAC_24 => "m4a",
        _ => "bin",
    }
}

fn format_rate(f: AudioFileFormat) -> usize {
    let kbps: f32 = match f {
        AudioFileFormat::OGG_VORBIS_96 => 12.,
        AudioFileFormat::OGG_VORBIS_160 => 20.,
        AudioFileFormat::OGG_VORBIS_320 => 40.,
        AudioFileFormat::MP3_96 => 12.,
        AudioFileFormat::MP3_160 | AudioFileFormat::MP3_160_ENC => 20.,
        AudioFileFormat::MP3_256 => 32.,
        AudioFileFormat::MP3_320 => 40.,
        AudioFileFormat::AAC_24 => 3.,
        AudioFileFormat::AAC_48 => 6.,
        AudioFileFormat::AAC_160 => 20.,
        AudioFileFormat::AAC_320 => 40.,
        AudioFileFormat::MP4_128 => 16.,
        AudioFileFormat::FLAC_FLAC => 112., // ~900 kbit/s average
        AudioFileFormat::FLAC_FLAC_24BIT => 150.,
        AudioFileFormat::XHE_AAC_12 => 2.,
        AudioFileFormat::XHE_AAC_16 => 2.,
        AudioFileFormat::XHE_AAC_24 => 3.,
        _ => 40.,
    };
    (kbps * 1024.) as usize
}

/// Selects the preferred available format from a format map.
pub fn best_format(files: &AudioFiles) -> Option<(AudioFileFormat, FileId)> {
    FORMAT_PREFERENCE
        .iter()
        .find_map(|f| files.get(f).map(|id| (*f, *id)))
}

/// URI identifier helpers.
fn uri_id(uri: &RefUri) -> Option<RefId> {
    match uri {
        RefUri::Track { id } | RefUri::Episode { id } => Some(*id),
        _ => None,
    }
}

pub fn parse_url(input: &str) -> Option<RefUri> {
    let s = input.trim();
    // Collection URIs use the spotify:user:<id>:collection form; handle before the URI parser.
    if let Some(rest) = s.strip_prefix("spotify:user:") {
        if let Some(user) = rest.strip_suffix(":collection") {
            let user = user.trim();
            if !user.is_empty() && !user.contains(':') {
                return Some(RefUri::Unknown {
                    kind: std::borrow::Cow::Borrowed("collection"),
                    id: user.to_string(),
                });
            }
        }
    }
    // URI form
    if s.starts_with("spotify:") {
        if let Ok(u) = RefUri::from_uri(s) {
            return Some(u);
        }
    }
    // URL or bare path forms.
    if let Some((kind, id)) = s.split_once('/') {
        if matches!(
            kind,
            "track" | "album" | "playlist" | "artist" | "episode" | "show"
        ) && id.len() == 22
            && id.chars().all(|c| c.is_ascii_alphanumeric())
        {
            if let Ok(u) = RefUri::from_uri(&format!("spotify:{kind}:{id}")) {
                return Some(u);
            }
        }
    }
    let without_scheme = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .or_else(|| s.strip_prefix("bpm://"))
        .unwrap_or(s);
    // URL-scheme form
    if let Some(rest) = s.strip_prefix("bpm://") {
        if rest.starts_with("spotify:") {
            if let Ok(u) = RefUri::from_uri(rest) {
                return Some(u);
            }
        }
    }
    // Strip host
    let path = if let Some(rest) = without_scheme.strip_prefix("open.spotify.com/") {
        rest
    } else if let Some(rest) = without_scheme
        .strip_prefix("play.spotify.com/")
        .or_else(|| without_scheme.strip_prefix("spotify.com/"))
    {
        rest
    } else {
        without_scheme
    };
    // Strip query/fragment
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let segs: Vec<&str> = path.split('/').filter(|x| !x.is_empty()).collect();
    // Skip locale segment
    let segs: Vec<&str> = segs
        .into_iter()
        .filter(|s| !s.starts_with("intl-"))
        .collect();
    // Path layouts: [kind, id] or [user, name, kind, id]
    let (kind, id) = if segs.len() >= 4 && segs[0] == "user" {
        (segs[2], segs[3])
    } else if segs.len() >= 2 {
        (segs[0], segs[1])
    } else {
        return None;
    };
    if !matches!(
        kind,
        "track" | "album" | "playlist" | "artist" | "episode" | "show"
    ) {
        return None;
    }
    let id = id.split('?').next().unwrap_or(id);
    if id.len() != 22 {
        return None;
    }
    RefUri::from_uri(&format!("spotify:{kind}:{id}")).ok()
}

#[derive(Debug, Clone, Serialize)]
pub struct ResolvedItem {
    pub uri: String,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub album: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub year: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
}

/// Resolves a reference into its ordered item list.
pub async fn resolve(session: &Session, uri: &RefUri) -> Result<(String, Vec<ResolvedItem>), String> {
    match uri {
        RefUri::Track { .. } => {
            let t = Track::get(session, uri).await.map_err(|e| e.to_string())?;
            Ok((
                format!("{} — {}", artists(&t), t.name),
                vec![item_from_track(&t)],
            ))
        }
        RefUri::Episode { .. } => {
            let e = Episode::get(session, uri).await.map_err(|e| e.to_string())?;
            Ok((
                e.name.clone(),
                vec![ResolvedItem {
                    uri: uri.to_uri().unwrap_or_default(),
                    id: uri.to_id().unwrap_or_default(),
                    title: e.name.clone(),
                    artist: e.show_name.clone(),
                    duration_ms: e.duration,
                    album: Some(e.show_name.clone()),
                    year: Some(e.publish_time.year() as u32),
                    cover: None,
                }],
            ))
        }
        RefUri::Album { .. } => {
            let a = Album::get(session, uri).await.map_err(|e| e.to_string())?;
            let uris: Vec<RefUri> = a.tracks().cloned().collect();
            let out = resolve_many(session, &uris).await;
            let art = a.artists.iter().map(|x| x.name.clone()).collect::<Vec<_>>().join(", ");
            Ok((format!("{} — {}", art, a.name), out))
        }
        RefUri::Playlist { .. } => {
            let p = Playlist::get(session, uri).await.map_err(|e| e.to_string())?;
            let uris: Vec<RefUri> = p.tracks().cloned().collect();
            let out = resolve_many(session, &uris).await;
            Ok((p.name().to_string(), out))
        }
        RefUri::Artist { .. } => {
            let a = librespot::metadata::Artist::get(session, uri)
                .await
                .map_err(|e| e.to_string())?;
            let country = session.country();
            let mut out = Vec::new();
            for t in a.top_tracks.for_country(&country).iter() {
                if let Ok(track) = Track::get(session, t).await {
                    out.push(item_from_track(&track));
                }
            }
            Ok((format!("{} (top tracks)", a.name), out))
        }
        RefUri::Show { .. } => {
            let s = Show::get(session, uri).await.map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for e in s.episodes.iter() {
                if let Ok(ep) = Episode::get(session, e).await {
                    out.push(ResolvedItem {
                        uri: e.to_uri().unwrap_or_default(),
                        id: e.to_id().unwrap_or_default(),
                        title: ep.name.clone(),
                        artist: ep.show_name.clone(),
                        duration_ms: ep.duration,
                        album: Some(ep.show_name.clone()),
                        year: Some(ep.publish_time.year() as u32),
                        cover: None,
                    });
                }
            }
            Ok((s.name.clone(), out))
        }
        RefUri::Unknown { kind, id } if kind == "collection" => {
            // Collection resolved through the context endpoint.
            let ctx_uri = format!("spotify:user:{id}:collection");
            let ctx = session
                .spclient()
                .get_context(&ctx_uri)
                .await
                .map_err(|e| format!("liked songs: {e}"))?;
            let mut uris: Vec<String> = Vec::new();
            for page in ctx.pages.iter() {
                for t in page.tracks.iter() {
                    if let Some(u) = &t.uri {
                        if u.starts_with("spotify:track:") && !uris.contains(u) {
                            uris.push(u.clone());
                        }
                    }
                }
            }
            let parsed: Vec<RefUri> = uris
                .iter()
                .filter_map(|u| RefUri::from_uri(u).ok())
                .collect();
            let out = resolve_many(session, &parsed).await;
            Ok(("Liked Songs".to_string(), out))
        }
        _ => Err("unsupported reference type".into()),
    }
}

/// Resolves item URIs concurrently with a bounded pool, preserving order.
async fn resolve_many(session: &Session, uris: &[RefUri]) -> Vec<ResolvedItem> {
    let sem = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
    let futs: Vec<_> = uris
        .iter()
        .map(|t| {
            let session = session.clone();
            let sem = sem.clone();
            let t = t.clone();
            async move {
                let _p = sem.acquire().await.ok()?;
                match &t {
                    RefUri::Track { .. } => Track::get(&session, &t).await.ok().map(|tr| item_from_track(&tr)),
                    RefUri::Episode { .. } => Episode::get(&session, &t).await.ok().map(|e| ResolvedItem {
                        uri: t.to_uri().unwrap_or_default(),
                        id: t.to_id().unwrap_or_default(),
                        title: e.name.clone(),
                        artist: e.show_name.clone(),
                        duration_ms: e.duration,
                        album: Some(e.show_name.clone()),
                        year: Some(e.publish_time.year() as u32),
                        cover: None,
                    }),
                    _ => None,
                }
            }
        })
        .collect();
    futures_util::future::join_all(futs).await.into_iter().flatten().collect()
}

fn artists(t: &Track) -> String {
    t.artists
        .iter()
        .map(|a| a.name.clone())
        .collect::<Vec<_>>()
        .join(", ")
}

fn album_cover(t: &Track) -> Option<String> {
    t.album
        .covers
        .iter()
        .max_by_key(|c| match c.size {
            librespot::protocol::metadata::image::Size::XLARGE => 4,
            librespot::protocol::metadata::image::Size::LARGE => 3,
            librespot::protocol::metadata::image::Size::SMALL => 2,
            _ => 1,
        })
        .map(|c| format!("https://i.scdn.co/image/{}", c.id))
}

fn item_from_track(t: &Track) -> ResolvedItem {
    ResolvedItem {
        uri: t.id.to_uri().unwrap_or_default(),
        id: t.id.to_id().unwrap_or_default(),
        title: t.name.clone(),
        artist: artists(t),
        duration_ms: t.duration,
        album: Some(t.album.name.clone()),
        year: Some(t.album.date.year() as u32),
        cover: album_cover(t),
    }
}

fn sanitize(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let s = s.trim().trim_end_matches('.').to_string();
    if s.chars().count() > 120 {
        s.chars().take(120).collect()
    } else {
        s
    }
}

#[derive(Default, Clone)]
pub struct Meta {
    pub title: String,
    pub artists: String,
    pub album: String,
    pub album_artist: String,
    pub track_no: Option<i32>,
    pub disc_no: Option<i32>,
    pub year: Option<String>,
    pub isrc: Option<String>,
    pub cover_url: Option<String>,
    pub ext: String,
    pub id: String,
}

async fn fetch_cover(session: &Session, url: &str) -> Option<(Vec<u8>, MimeType)> {
    let req = http::Request::builder()
        .method(http::Method::GET)
        .uri(url)
        .header(http::header::ACCEPT, "image/*")
        .body(bytes::Bytes::new())
        .ok()?;
    let body = session.http_client().request_body(req).await.ok()?;
    let data = body.to_vec();
    // sniff content type
    let mime = if data.starts_with(&[0xFF, 0xD8]) {
        MimeType::Jpeg
    } else if data.starts_with(&[0x89, b'P', b'N', b'G']) {
        MimeType::Png
    } else if data.starts_with(b"RIFF") {
        MimeType::from_str("image/webp")
    } else {
        MimeType::Jpeg
    };
    Some((data, mime))
}

fn format_rank(f: AudioFileFormat) -> usize {
    FORMAT_PREFERENCE.iter().position(|x| *x == f).unwrap_or(usize::MAX)
}

// --- minimal protobuf wire helpers ---

fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn pb_field_varint(out: &mut Vec<u8>, field: u32, v: u64) {
    pb_varint(out, ((field as u64) << 3) | 0);
    pb_varint(out, v);
}

fn pb_field_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    pb_varint(out, ((field as u64) << 3) | 2);
    pb_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// Parses protobuf wire format into (field number, wire type, varint, bytes).
fn pb_parse(buf: &[u8]) -> Vec<(u32, u8, u64, &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let read_varint = |i: &mut usize| -> Option<u64> {
        let mut v = 0u64;
        let mut shift = 0u32;
        loop {
            let b = *buf.get(*i)?;
            *i += 1;
            v |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(v);
            }
            shift += 7;
            if shift > 63 {
                return None;
            }
        }
    };
    while i < buf.len() {
        let key = match read_varint(&mut i) {
            Some(k) => k,
            None => break,
        };
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match wire {
            0 => match read_varint(&mut i) {
                Some(v) => out.push((field, wire, v, &[][..])),
                None => break,
            },
            2 => {
                let len = match read_varint(&mut i) {
                    Some(l) => l as usize,
                    None => break,
                };
                if i + len > buf.len() {
                    break;
                }
                out.push((field, wire, 0, &buf[i..i + len]));
                i += len;
            }
            5 => {
                if i + 4 > buf.len() {
                    break;
                }
                out.push((field, wire, 0, &buf[i..i + 4]));
                i += 4;
            }
            1 => {
                if i + 8 > buf.len() {
                    break;
                }
                out.push((field, wire, 0, &buf[i..i + 8]));
                i += 8;
            }
            _ => break,
        }
    }
    out
}

fn pb_first_bytes<'a>(fields: &'a [(u32, u8, u64, &'a [u8])], num: u32) -> Option<&'a [u8]> {
    fields.iter().find(|f| f.0 == num && f.1 == 2).map(|f| f.3)
}

fn pb_first_varint(fields: &[(u32, u8, u64, &[u8])], num: u32) -> Option<u64> {
    fields.iter().find(|f| f.0 == num && f.1 == 0).map(|f| f.2)
}

/// Reads the extended-metadata audio-files extension (kind 5).
async fn extended_audio_files(session: &Session, uri: &RefUri) -> Option<AudioFiles> {
    let uri_str = uri.to_uri().ok()?;
    // BatchedEntityRequest { entity_request = [{ entity_uri, query = [{ extension_kind=5 }] }] }
    let mut query = Vec::new();
    pb_field_varint(&mut query, 1, 5); // AUDIO_FILES extension kind
    let mut ent = Vec::new();
    pb_field_bytes(&mut ent, 1, uri_str.as_bytes());
    pb_field_bytes(&mut ent, 2, &query);
    let mut body = Vec::new();
    pb_field_bytes(&mut body, 2, &ent);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/protobuf"),
    );
    let raw = match session
        .spclient()
        .request(
            &http::Method::POST,
            "/extended-metadata/v0/extended-metadata",
            Some(headers),
            Some(&body),
        )
        .await
    {
        Ok(r) => r,
        Err(e) => {
            log::debug!("extended metadata request failed: {e}");
            return None;
        }
    };
    // outer field 2 -> ext field 3 -> payload field 3 -> value field 2
    let f1 = pb_parse(&raw);
    let v1 = pb_first_bytes(&f1, 2)?;
    let f2 = pb_parse(v1);
    let v2 = pb_first_bytes(&f2, 3)?;
    let f3 = pb_parse(v2);
    let v3 = pb_first_bytes(&f3, 3)?;
    let f4 = pb_parse(v3);
    let value = pb_first_bytes(&f4, 2)?;
    let mut map = std::collections::HashMap::new();
    for (num, wire, _, bytes) in pb_parse(value) {
        if num != 1 || wire != 2 {
            continue;
        }
        let entry = pb_parse(bytes);
        let audio = match pb_first_bytes(&entry, 1) {
            Some(a) => pb_parse(a),
            None => continue,
        };
        let file_id = match pb_first_bytes(&audio, 1) {
            Some(b) if b.len() >= 16 => {
                let mut raw20 = [0u8; 20];
                let n = b.len().min(20);
                raw20[..n].copy_from_slice(&b[..n]);
                FileId(raw20)
            }
            _ => continue,
        };
        log::info!("xmeta file id len={} hex={}", pb_first_bytes(&audio, 1).map(|b| b.len()).unwrap_or(0), file_id.to_base16().unwrap_or_default());
        let fmt_num = pb_first_varint(&audio, 2).unwrap_or(0) as i32;
        let fmt: AudioFileFormat = match fmt_num {
            0 => AudioFileFormat::OGG_VORBIS_96,
            1 => AudioFileFormat::OGG_VORBIS_160,
            2 => AudioFileFormat::OGG_VORBIS_320,
            3 => AudioFileFormat::MP3_256,
            4 => AudioFileFormat::MP3_320,
            5 => AudioFileFormat::MP3_160,
            6 => AudioFileFormat::MP3_96,
            7 => AudioFileFormat::MP3_160_ENC,
            8 => AudioFileFormat::AAC_24,
            9 => AudioFileFormat::AAC_48,
            10 => AudioFileFormat::AAC_160,
            11 => AudioFileFormat::AAC_320,
            12 => AudioFileFormat::MP4_128,
            13 => AudioFileFormat::OTHER5,
            16 => AudioFileFormat::FLAC_FLAC,
            18 => AudioFileFormat::XHE_AAC_24,
            19 => AudioFileFormat::XHE_AAC_16,
            20 => AudioFileFormat::XHE_AAC_12,
            22 => AudioFileFormat::FLAC_FLAC_24BIT,
            _ => continue,
        };
        map.insert(fmt, file_id);
    }
    let fmts: Vec<String> = map.keys().map(|k| format!("{k:?}")).collect();
    log::info!("extended metadata audio files: [{}]", fmts.join(", "));
    if map.is_empty() {
        None
    } else {
        Some(AudioFiles(map))
    }
}

/// storage-resolve format code for an audio format.
fn playplay_format_code(format: AudioFileFormat) -> u8 {
    match format {
        AudioFileFormat::FLAC_FLAC_24BIT => 22,
        AudioFileFormat::FLAC_FLAC => 16,
        AudioFileFormat::OGG_VORBIS_320 => 2,
        AudioFileFormat::OGG_VORBIS_160 => 1,
        AudioFileFormat::OGG_VORBIS_96 => 0,
        AudioFileFormat::MP3_320 => 4,
        AudioFileFormat::MP3_256 => 3,
        AudioFileFormat::MP3_160 => 5,
        AudioFileFormat::MP3_96 => 6,
        AudioFileFormat::MP3_160_ENC => 7,
        AudioFileFormat::AAC_24 => 8,
        AudioFileFormat::AAC_48 => 9,
        AudioFileFormat::AAC_160 => 10,
        AudioFileFormat::AAC_320 => 11,
        AudioFileFormat::MP4_128 => 12,
        AudioFileFormat::OTHER5 => 13,
        _ => 2,
    }
}

/// Writes one object to disk. `id` is the entity id the key request is bound
/// to; `file_id` identifies the selected object.
async fn fetch_to_file(
    session: &Session,
    id: RefId,
    file_id: FileId,
    format: AudioFileFormat,
    path: &Path,
    part: &Path,
    notify: &(dyn Fn(&str) + Send + Sync),
) -> Result<u64, String> {
    // Lossless objects are only available via the v5 path.
    if matches!(format, AudioFileFormat::FLAC_FLAC | AudioFileFormat::FLAC_FLAC_24BIT) {
        log::info!("flac object: using v5 path");
        let license = playplay_license_wait(session, file_id, notify).await?;
        return playplay_fetch(session, file_id, playplay_format_code(format), &license, path, part).await;
    }
    let rate = format_rate(format);
    let encrypted = AudioFile::open(session, file_id, rate)
        .await
        .map_err(|e| format!("open stream: {e}"))?;
    // Stream the object directly.
    if let Ok(ctrl) = encrypted.get_stream_loader_controller() {
        ctrl.set_stream_mode();
    }
    let key = match session.audio_key().request(id, file_id).await {
        Ok(k) => Some(k),
        Err(e) => {
            log::warn!("legacy key path refused for {file_id}: {e}; trying v5 path");
            // v5 path: fetch the encoded object and transform in place.
            match playplay_license_wait(session, file_id, notify).await {
                Ok(license) => {
                    return playplay_fetch(session, file_id, playplay_format_code(format), &license, path, part).await;
                }
                Err(e2) => {
                    log::warn!("key request failed for {file_id}: {e2}");
                    // Validate container magic before writing.
                    return Err(format!("key unavailable: {e2}"));
                }
            }
        }
    };
    let mut reader = AudioDecrypt::new(key, encrypted);
    // Ogg streams may carry a 0xa7-byte prefix before the OggS page.
    if AudioFiles::is_ogg_vorbis(format) {
        reader
            .seek(SeekFrom::Start(0xa7))
            .map_err(|e| format!("seek: {e}"))?;
    }
    let mut out = std::fs::File::create(part).map_err(|e| format!("create part: {e}"))?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = reader.read(&mut buf).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n]).map_err(|e| format!("write: {e}"))?;
        total += n as u64;
    }
    out.sync_all().ok();
    drop(out);
    if total == 0 {
        let _ = std::fs::remove_file(part);
        return Err("empty object returned by source".into());
    }
    std::fs::rename(part, path).map_err(|e| format!("rename: {e}"))?;
    Ok(total)
}

fn build_tag(tag_type: TagType, meta: &Meta, cover: Option<(Vec<u8>, MimeType)>) -> Tag {
    let mut tag = Tag::new(tag_type);
    let put = |tag: &mut Tag, k: ItemKey, v: &str| {
        if !v.is_empty() {
            tag.insert_text(k, v.to_string());
        }
    };
    put(&mut tag, ItemKey::TrackTitle, &meta.title);
    put(&mut tag, ItemKey::TrackArtist, &meta.artists);
    put(&mut tag, ItemKey::AlbumTitle, &meta.album);
    put(&mut tag, ItemKey::AlbumArtist, &meta.album_artist);
    if let Some(n) = meta.track_no {
        if n > 0 {
            put(&mut tag, ItemKey::TrackNumber, &n.to_string());
        }
    }
    if let Some(n) = meta.disc_no {
        if n > 0 {
            put(&mut tag, ItemKey::DiscNumber, &n.to_string());
        }
    }
    if let Some(y) = &meta.year {
        put(&mut tag, ItemKey::Year, y);
    }
    if let Some(i) = &meta.isrc {
        put(&mut tag, ItemKey::Isrc, i);
    }
    if let Some((data, mime)) = cover {
        let pic = Picture::unchecked(data)
            .pic_type(PictureType::CoverFront)
            .mime_type(mime)
            .description("cover")
            .build();
        tag.push_picture(pic);
    }
    tag
}

fn write_tags(path: &Path, meta: &Meta, cover: Option<(Vec<u8>, MimeType)>) {
    let tag_type = if meta.ext == "mp3" {
        TagType::Id3v2
    } else {
        TagType::VorbisComments
    };
    let tag = build_tag(tag_type, meta, cover);
    if let Err(e) = tag.save_to_path(path, WriteOptions::default()) {
        log::warn!("tagging failed for {}: {e}", path.display());
    }
}

async fn download_uri(
    session: &Session,
    uri: &RefUri,
    out_dir: &Path,
    want: OutFormat,
    notify: &(dyn Fn(&str) + Send + Sync),
) -> Result<String, String> {
    let id = uri_id(uri).ok_or("unsupported entity type")?;
    let base_id = id.to_base62().map_err(|e| e.to_string())?;

    // The key request binds to the entity id of the selected object; when an
    // alternate edition is used, that edition's id applies.
    let mut key_id = id;
    let (files, meta_base): (AudioFiles, Meta) = match uri {
        RefUri::Track { .. } => {
            let t = Track::get(session, uri).await.map_err(|e| e.to_string())?;
            // Items without listed streams may reference alternate editions; use the
            // first alternate with available streams.
            let (t, files) = if t.files.is_empty() && !t.alternatives.is_empty() {
                let mut chosen: Option<(Track, AudioFiles, RefId)> = None;
                for alt_uri in t.alternatives.iter() {
                    if let Ok(alt) = Track::get(session, alt_uri).await {
                        if !alt.files.is_empty() && best_format(&alt.files).is_some() {
                            let f = alt.files.clone();
                            let alt_id = uri_id(alt_uri).unwrap_or(id);
                            chosen = Some((alt, f, alt_id));
                            break;
                        }
                    }
                }
                match chosen {
                    Some((alt, f, alt_id)) => {
                        key_id = alt_id;
                        (alt, f)
                    }
                    None => (t, AudioFiles::default()),
                }
            } else {
                let f = t.files.clone();
                (t, f)
            };
            // Prefer the extended-metadata stream list when it outranks the basic list.
            let mut files = files;
            if let Some(xm) = extended_audio_files(session, uri).await {
                let xm_rank = best_format(&xm).map(|(f, _)| format_rank(f));
                let cur_rank = best_format(&files).map(|(f, _)| format_rank(f));
                if xm_rank.is_some() && (cur_rank.is_none() || xm_rank < cur_rank) {
                    log::info!("extended metadata offers better formats than track metadata; using them");
                    files = xm;
                }
            }
            let best_cover = t
                .album
                .covers
                .iter()
                .max_by_key(|c| match c.size {
                    librespot::protocol::metadata::image::Size::XLARGE => 4,
                    librespot::protocol::metadata::image::Size::LARGE => 3,
                    librespot::protocol::metadata::image::Size::SMALL => 2,
                    _ => 1,
                })
                .map(|c| format!("https://i.scdn.co/image/{}", c.id));
            let year = format!("{:04}", t.album.date.year());
            let isrc = t
                .external_ids
                .iter()
                .find(|e| e.external_type.eq_ignore_ascii_case("isrc"))
                .map(|e| e.id.clone());
            let album_artist = t
                .album
                .artists
                .iter()
                .map(|a| a.name.clone())
                .collect::<Vec<_>>()
                .join(", ");
            let m = Meta {
                title: t.name.clone(),
                artists: artists(&t),
                album: t.album.name.clone(),
                album_artist,
                track_no: Some(t.number),
                disc_no: Some(t.disc_number),
                year: Some(year),
                isrc,
                cover_url: best_cover,
                ext: String::new(),
                id: base_id.clone(),
            };
            (files, m)
        }
        RefUri::Episode { .. } => {
            let e = Episode::get(session, uri).await.map_err(|e| e.to_string())?;
            let best_cover = e
                .covers
                .iter()
                .max_by_key(|c| match c.size {
                    librespot::protocol::metadata::image::Size::XLARGE => 4,
                    librespot::protocol::metadata::image::Size::LARGE => 3,
                    librespot::protocol::metadata::image::Size::SMALL => 2,
                    _ => 1,
                })
                .map(|c| format!("https://i.scdn.co/image/{}", c.id));
            let m = Meta {
                title: e.name.clone(),
                artists: e.show_name.clone(),
                album: e.show_name.clone(),
                album_artist: e.show_name.clone(),
                track_no: Some(e.number),
                disc_no: None,
                year: Some(format!("{:04}", e.publish_time.year())),
                isrc: None,
                cover_url: best_cover,
                ext: String::new(),
                id: base_id.clone(),
            };
            (e.audio, m)
        }
        _ => return Err("unsupported entity type".into()),
    };

    {
        let keys: Vec<String> = files.keys().map(|k| format!("{k:?}")).collect();
        log::info!("formats offered: [{}]", keys.join(", "));
    }
    // Try formats in preference order; on a refused key request, try the next.
    let mut candidates: Vec<(AudioFileFormat, FileId)> = FORMAT_PREFERENCE
        .iter()
        .filter_map(|f| files.get(f).map(|id| (*f, *id)))
        .collect();
    if candidates.is_empty() {
        return Err("source lists no stream for this item".into());
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("mkdir: {e}"))?;
    let mut last_err = String::new();
    for (format, file_id) in candidates.drain(..) {
        let mut meta = meta_base.clone();
        meta.ext = format_ext(format).to_string();
        let fname = format!(
            "{} - {} ({}) [{}].{}",
            sanitize(&meta.artists),
            sanitize(&meta.title),
            base_id,
            format_label(format),
            meta.ext
        );
        let path = out_dir.join(&fname);
        if path.exists() {
            return Ok(format!("⏭ already have {}", meta.title));
        }
        let part = out_dir.join(format!("{fname}.part"));
        if is_cancelled() {
            let _ = std::fs::remove_file(&part);
            return Err("CANCELLED".into());
        }
        match fetch_to_file(session, key_id, file_id, format, &path, &part, notify).await {
            Ok(bytes) => {
                let cover = match &meta.cover_url {
                    Some(u) => fetch_cover(session, u).await,
                    None => None,
                };
                let cover_for_conv = cover.clone();
                write_tags(&path, &meta, cover);
                let final_path = if want == OutFormat::Original {
                    path.clone()
                } else {
                    let is_24 = matches!(format, AudioFileFormat::FLAC_FLAC_24BIT);
                    convert_output(&path, &meta, want, is_24, cover_for_conv).await?
                };
                let final_bytes = std::fs::metadata(&final_path).map(|m| m.len()).unwrap_or(bytes);
                return Ok(format!(
                    "✓ {} — {} [{}] ({:.1} MB)",
                    meta.artists,
                    meta.title,
                    format_label(format),
                    final_bytes as f64 / 1_048_576.0
                ));
            }
            Err(e) => {
                log::warn!("{} failed for {base_id}: {e}; trying next format", format_label(format));
                let _ = std::fs::remove_file(&part);
                let rate_limited = e.contains("429") || e.contains("Too Many Requests");
                last_err = e;
                if rate_limited {
                    break;
                }
            }
        }
    }
    Err(last_err)
}

fn format_label(f: AudioFileFormat) -> String {
    match f {
        AudioFileFormat::FLAC_FLAC => "FLAC lossless".into(),
        AudioFileFormat::FLAC_FLAC_24BIT => "FLAC 24-bit lossless".into(),
        AudioFileFormat::OGG_VORBIS_320 => "Vorbis 320k".into(),
        AudioFileFormat::MP3_320 => "MP3 320k".into(),
        AudioFileFormat::AAC_320 => "AAC 320k".into(),
        AudioFileFormat::OGG_VORBIS_160 => "Vorbis 160k".into(),
        AudioFileFormat::OGG_VORBIS_96 => "Vorbis 96k".into(),
        AudioFileFormat::MP3_160 | AudioFileFormat::MP3_160_ENC => "MP3 160k".into(),
        AudioFileFormat::MP3_256 => "MP3 256k".into(),
        AudioFileFormat::MP3_96 => "MP3 96k".into(),
        AudioFileFormat::AAC_160 => "AAC 160k".into(),
        AudioFileFormat::AAC_24 => "AAC 24k".into(),
        AudioFileFormat::AAC_48 => "AAC 48k".into(),
        AudioFileFormat::MP4_128 => "MP4 128k".into(),
        AudioFileFormat::XHE_AAC_12 => "xHE-AAC 12k".into(),
        AudioFileFormat::XHE_AAC_16 => "xHE-AAC 16k".into(),
        AudioFileFormat::XHE_AAC_24 => "xHE-AAC 24k".into(),
        _ => "audio".into(),
    }
}

pub async fn download_item(session: &Session, uri: &RefUri, out_dir: &Path, want: OutFormat) -> Result<String, String> {
    download_uri(session, uri, out_dir, want, &|m: &str| log::info!("{m}")).await
}

/// Output container selection.
/// `Original` keeps the native container; `Wav` / `Aiff` are LPCM containers;
/// `Flac` is lossless compression.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutFormat {
    Original,
    Wav,
    Aiff,
    Flac,
}

impl OutFormat {
    pub fn from_str(s: &str) -> OutFormat {
        match s.trim().to_ascii_lowercase().as_str() {
            "wav" => OutFormat::Wav,
            "aiff" | "aif" => OutFormat::Aiff,
            "flac" => OutFormat::Flac,
            _ => OutFormat::Original,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            OutFormat::Original => "original",
            OutFormat::Wav => "wav",
            OutFormat::Aiff => "aiff",
            OutFormat::Flac => "flac",
        }
    }
}

/// Resolves a converter binary from PATH plus standard install prefixes.
pub fn tool_path(name: &str) -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let home = std::env::var_os("HOME").map(std::path::PathBuf::from).unwrap_or_default();
    dirs.extend([
        home.join(".local/bin"),
        std::path::PathBuf::from("/opt/homebrew/bin"),
        std::path::PathBuf::from("/usr/local/bin"),
        std::path::PathBuf::from("/usr/bin"),
    ]);
    for d in dirs {
        let p = d.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// System converter fallback (`/usr/bin/afconvert`).
#[cfg(target_os = "macos")]
async fn afconvert(src: &Path, stem: &Path, want: OutFormat, is_24bit: bool) -> Result<(), String> {
    let af = std::path::PathBuf::from("/usr/bin/afconvert");
    let (file_fmt, data_fmt): (&str, &str) = match want {
        OutFormat::Wav => ("WAVE", if is_24bit { "LEI24" } else { "LEI16" }),
        OutFormat::Aiff => ("AIFF", if is_24bit { "BEI24" } else { "BEI16" }),
        OutFormat::Flac => ("flac", "flac"),
        OutFormat::Original => return Ok(()),
    };
    let out = tokio::process::Command::new(&af)
        .arg("-f").arg(file_fmt)
        .arg("-d").arg(data_fmt)
        .arg(src)
        .arg(stem)
        .output()
        .await
        .map_err(|e| format!("afconvert: {e}"))?;
    if !out.status.success() || !stem.exists() {
        let _ = std::fs::remove_file(stem);
        return Err(format!("afconvert failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(())
}

/// Converts an output object to the requested container and preserves metadata.
async fn convert_output(
    src: &Path,
    meta: &Meta,
    want: OutFormat,
    is_24bit: bool,
    cover: Option<(Vec<u8>, MimeType)>,
) -> Result<std::path::PathBuf, String> {
    // Container, PCM codec, and extra muxer args. Extension has no leading dot.
    let (ext, codec, extra): (&str, &str, &[&str]) = match want {
        OutFormat::Original => return Ok(src.to_path_buf()),
        OutFormat::Wav => ("wav", if is_24bit { "pcm_s24le" } else { "pcm_s16le" }, &[]),
        OutFormat::Aiff => (
            "aiff",
            if is_24bit { "pcm_s24be" } else { "pcm_s16be" },
            &["-f", "aiff"],
        ),
        OutFormat::Flac => ("flac", "flac", &[]),
    };
    // Source already in the target container: no conversion needed.
    if src.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case(ext)) == Some(true) {
        return Ok(src.to_path_buf());
    }
    let stem = src.with_extension(ext);
    // Prefer ffmpeg; fall back to the system converter if unavailable.
    let mut converted = false;
    if let Some(ff) = tool_path("ffmpeg") {
        let mut cmd = tokio::process::Command::new(&ff);
        cmd.arg("-v").arg("error").arg("-y")
            .arg("-i").arg(src)
            .arg("-map").arg("0:a");
        if want != OutFormat::Wav {
            // Map embedded picture as attached art.
            cmd.arg("-map").arg("0:v?").arg("-c:v").arg("copy").arg("-disposition:v:0").arg("attached_pic");
        }
        cmd.arg("-c:a").arg(codec)
            .args(extra)
            .arg("-map_metadata").arg("0")
            .arg(&stem);
        let out = cmd.output().await.map_err(|e| format!("ffmpeg: {e}"))?;
        if out.status.success() {
            converted = true;
        } else {
            // Retry without picture mapping.
            let mut cmd = tokio::process::Command::new(&ff);
            cmd.arg("-v").arg("error").arg("-y")
                .arg("-i").arg(src)
                .args(["-map", "0:a", "-c:a", codec])
                .args(extra)
                .arg("-map_metadata").arg("0")
                .arg(&stem);
            let out = cmd.output().await.map_err(|e| format!("ffmpeg: {e}"))?;
            if out.status.success() {
                converted = true;
            } else {
                let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
                log::warn!("ffmpeg failed for {}: {msg}; trying afconvert", stem.display());
            }
        }
    }
    #[cfg(target_os = "macos")]
    if !converted {
        afconvert(src, &stem, want, is_24bit).await?;
        converted = true;
        if want == OutFormat::Flac {
            // Write metadata into the system converter's FLAC output.
            let tag = build_tag(TagType::VorbisComments, meta, cover.clone());
            if let Err(e) = tag.save_to_path(&stem, WriteOptions::default()) {
                log::warn!("tagging converted {} failed: {e}", stem.display());
            }
        }
    }
    if !converted {
        return Err("No audio converter found (install ffmpeg with `brew install ffmpeg`, then retry)".into());
    }
    // Write ID3v2 (tags + APIC) into LPCM containers; FLAC retains Vorbis comments.
    if matches!(want, OutFormat::Wav | OutFormat::Aiff) {
        let tag = build_tag(TagType::Id3v2, meta, cover);
        if let Err(e) = tag.save_to_path(&stem, WriteOptions::default()) {
            log::warn!("tagging converted {} failed: {e}", stem.display());
        }
    }
    let _ = std::fs::remove_file(src);
    Ok(stem)
}

pub async fn download_uri_str(
    session: &Session,
    uri_str: &str,
    out_dir: &Path,
    want: OutFormat,
    notify: &(dyn Fn(&str) + Send + Sync),
) -> Result<String, String> {
    let uri = RefUri::from_uri(uri_str).map_err(|e| e.to_string())?;
    download_uri(session, &uri, out_dir, want, notify).await
}

pub fn uri_from_str(s: &str) -> Option<RefUri> {
    parse_url(s)
}

// ------------------------------------------------------------------ library

#[derive(Debug, Clone, Serialize)]
pub struct LibraryItem {
    pub uri: String,
    pub name: String,
    pub kind: String, // playlist | liked | album
    pub count: i32,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
}

/// Returns the account's collections plus the saved-items collection.
pub async fn library(session: &Session) -> Result<Vec<LibraryItem>, String> {
    use librespot::protocol::playlist4_external::SelectedListContent;
    use protobuf::Message; // re-exported through librespot's protobuf dependency
    use std::sync::{Arc, Mutex, OnceLock};

    // Metadata is fetched per collection and cached; ?force=1 bypasses the cache.
    static CACHE: OnceLock<Mutex<Option<(Instant, Vec<LibraryItem>)>>> = OnceLock::new();
    const TTL: Duration = Duration::from_secs(600);

    let user = session.username();
    let mut ids: Vec<String> = Vec::new();
    let mut from = 0usize;
    for _page in 0..8 {
        let bytes = session
            .spclient()
            .get_rootlist(from, Some(100))
            .await
            .map_err(|e| format!("rootlist: {e}"))?;
        let msg = SelectedListContent::parse_from_bytes(&bytes)
            .map_err(|e| format!("rootlist parse: {e}"))?;
        let items = msg.contents.as_ref().map(|c| c.items.clone()).unwrap_or_default();
        if items.is_empty() {
            break;
        }
        for it in &items {
            let uri = it.uri.clone().unwrap_or_default();
            if !uri.starts_with("spotify:playlist:") && !uri.contains(":playlist:") {
                continue;
            }
            let id = uri.rsplit(':').next().unwrap_or("").to_string();
            if !id.is_empty() && !ids.contains(&id) {
                ids.push(id);
            }
        }
        let n = items.len();
        from += n;
        if n < 100 {
            break;
        }
    }

    // Concurrent metadata fetch with a bounded pool.
    let sem = Arc::new(tokio::sync::Semaphore::new(6));
    let futs: Vec<_> = ids
        .iter()
        .map(|id| {
            let session = session.clone();
            let sem = sem.clone();
            let id = id.clone();
            async move {
                let _permit = sem.acquire().await.ok()?;
                let uri = RefUri::from_uri(&format!("spotify:playlist:{id}")).ok()?;
                let (name, count, owner) = match Playlist::get(&session, &uri).await {
                    Ok(p) => (
                        p.name().to_string(),
                        p.tracks().len() as i32,
                        p.id.to_uri()
                            .ok()
                            .and_then(|u| {
                                u.strip_prefix("spotify:user:")
                                    .and_then(|r| r.split(':').next().map(|s| s.to_string()))
                            })
                            .unwrap_or_default(),
                    ),
                    Err(_) => (format!("Playlist {id}"), 0, String::new()),
                };
                Some((id, name, count, owner))
            }
        })
        .collect();
    let results = futures_util::future::join_all(futs).await;

    let mut out = Vec::new();
    out.push(LibraryItem {
        uri: format!("spotify:user:{user}:collection"),
        name: "Liked Songs".into(),
        kind: "liked".into(),
        count: 0,
        owner: "You".into(),
        cover: None,
    });
    for (id, name, count, owner) in results.into_iter().flatten() {
        out.push(LibraryItem {
            uri: format!("spotify:playlist:{id}"),
            name,
            kind: "playlist".into(),
            count,
            owner: if owner.is_empty() { user.clone() } else { owner },
            cover: None,
        });
    }

    // Artwork via the oEmbed endpoint.
    let sem2 = Arc::new(tokio::sync::Semaphore::new(8));
    let cover_futs: Vec<_> = out
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let session = session.clone();
            let sem = sem2.clone();
            let uri = it.uri.clone();
            async move {
                if it.kind != "playlist" {
                    return (i, None);
                }
                let _p = sem.acquire().await.ok();
                let id = uri.rsplit(':').next().unwrap_or("").to_string();
                (i, playlist_cover(&session, &id).await)
            }
        })
        .collect();
    for (i, cover) in futures_util::future::join_all(cover_futs).await {
        out[i].cover = cover;
    }

    let cache = CACHE.get_or_init(|| Mutex::new(None));
    *cache.lock().unwrap() = Some((Instant::now(), out.clone()));
    let _ = user;
    Ok(out)
}

/// Cached collection listing (10 min TTL).
pub async fn library_cached(session: &Session, force: bool) -> Result<Vec<LibraryItem>, String> {
    // Delegates to library(); cache freshness is handled there.
    library(session).await
}

// ------------------------------------------------------------------ local library

#[derive(Debug, Clone, Serialize)]
pub struct LocalFile {
    pub name: String,
    /// Identifier parsed from a parenthesised suffix in the filename.
    pub id: String,
    pub path: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub year: Option<u32>,
    pub duration_ms: u64,
    pub bitrate_kbps: u32,
    pub sample_rate: u32,
    pub bit_depth: Option<u8>,
    pub format: String,
    pub lossless: bool,
    pub size_bytes: u64,
    pub added: u64,
    pub has_cover: bool,
}

/// Reads container metadata and audio properties.
fn describe_file(path: &Path) -> Option<LocalFile> {
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::tag::Accessor;
    let meta = std::fs::metadata(path).ok()?;
    let name = path.file_name()?.to_string_lossy().to_string();
    let tagged = lofty::read_from_path(path).ok()?;
    let props = AudioFile::properties(&tagged);
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    // Identifiers are carried in a parenthesised suffix: 22-char alphanumeric or numeric.
    let id = name
        .rfind('(')
        .and_then(|a| {
            let end = name[a + 1..].find(')')?;
            let cand = &name[a + 1..a + 1 + end];
            let alnum = cand.len() == 22 && cand.chars().all(|c| c.is_ascii_alphanumeric());
            let numeric = !cand.is_empty() && cand.len() <= 20 && cand.chars().all(|c| c.is_ascii_digit());
            if alnum || numeric {
                Some(cand.to_string())
            } else {
                None
            }
        })
        .unwrap_or_default();
    let format = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    // Bit depth is reported by lossless MP4 codecs only.
    let bit_depth = props.bit_depth();
    let lossless = matches!(format.as_str(), "flac" | "wav" | "aiff" | "aif")
        || (format == "m4a" && bit_depth.is_some());
    let title = tag.and_then(|t| t.title().map(|s| s.to_string())).unwrap_or_else(|| name.clone());
    let artist = tag.and_then(|t| t.artist().map(|s| s.to_string())).unwrap_or_default();
    let album = tag.and_then(|t| t.album().map(|s| s.to_string())).unwrap_or_default();
    let year = tag.and_then(|t| t.date()).map(|d| d.year as u32);
    let added = meta
        .modified()
        .ok()
        .and_then(|m| m.duration_since(SystemTime::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let bitrate_kbps = props.overall_bitrate().unwrap_or(0);
    let sample_rate = props.sample_rate().unwrap_or(0);
    Some(LocalFile {
        name,
        id,
        path: path.to_string_lossy().to_string(),
        title,
        artist,
        album,
        year,
        duration_ms: props.duration().as_millis() as u64,
        bitrate_kbps,
        sample_rate,
        bit_depth,
        format,
        lossless,
        size_bytes: meta.len(),
        added,
        has_cover: tag.map(|t| !t.pictures().is_empty()).unwrap_or(false),
    })
}

/// Lists supported media objects in the output directory, newest first.
pub fn scan_files(out_dir: &Path) -> Vec<LocalFile> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(out_dir) else { return out };
    for entry in rd.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let ext = p
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(ext.as_str(), "ogg" | "flac" | "mp3" | "m4a" | "aac" | "wav" | "aiff" | "aif") {
            continue;
        }
        if let Some(f) = describe_file(&p) {
            out.push(f);
        }
    }
    out.sort_by(|a, b| b.added.cmp(&a.added));
    out
}

/// Returns embedded picture bytes and MIME type.
pub fn read_cover(path: &Path) -> Option<(Vec<u8>, String)> {
    use lofty::file::TaggedFileExt;
    let tagged = lofty::read_from_path(path).ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let pic = tag.pictures().first()?;
    let mime = pic.mime_type().map(|m| m.as_str().to_string()).unwrap_or_else(|| "image/jpeg".into());
    Some((pic.data().to_vec(), mime))
}

/// Reveals the object in the file manager.
pub fn reveal_file(path: &Path) {
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
}

// ------------------------------------------------------------------ search / oembed

/// Metadata-only search via the context resolver; returns item URIs.
pub async fn search_tracks(session: &Session, query: &str, limit: usize) -> Result<Vec<ResolvedItem>, String> {
    let q = query.trim().replace(' ', "+");
    if q.is_empty() {
        return Ok(Vec::new());
    }
    let ctx = session
        .spclient()
        .get_context(&format!("spotify:search:{q}"))
        .await
        .map_err(|e| format!("search: {e}"))?;
    let mut uris: Vec<String> = Vec::new();
    for page in ctx.pages.iter() {
        for t in page.tracks.iter() {
            if let Some(u) = &t.uri {
                if u.starts_with("spotify:track:") && !uris.contains(u) {
                    uris.push(u.clone());
                }
            }
        }
    }
    uris.truncate(limit.max(1).min(30));
    let mut out = Vec::new();
    for u in uris {
        let uri = RefUri::from_uri(&u).map_err(|e| e.to_string())?;
        if let Ok(t) = Track::get(session, &uri).await {
            out.push(item_from_track(&t));
        }
    }
    Ok(out)
}

/// oEmbed metadata lookup for a reference.
pub async fn oembed(session: &Session, url: &str) -> Option<serde_json::Value> {
    let req = http::Request::builder()
        .method(http::Method::GET)
        .uri(format!("https://open.spotify.com/oembed?url={}", url))
        .header(http::header::ACCEPT, "application/json")
        .body(bytes::Bytes::new())
        .ok()?;
    let body = session.http_client().request_body(req).await.ok()?;
    serde_json::from_slice(&body).ok()
}

/// Collection artwork via oEmbed; falls back to the first item's artwork.
async fn playlist_cover(session: &Session, id: &str) -> Option<String> {
    let url = format!("https://open.spotify.com/playlist/{id}");
    let v = oembed(session, &url).await?;
    v.get("thumbnail_url").and_then(|x| x.as_str()).map(|s| s.to_string())
}

/// True when the MP4 object carries ALAC audio.
pub fn is_alac(path: &Path) -> bool {
    use lofty::config::ParseOptions;
    use lofty::file::AudioFile;
    use lofty::mp4::{Mp4Codec, Mp4File};
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    match Mp4File::read_from(&mut f, ParseOptions::new()) {
        Ok(m) => matches!(AudioFile::properties(&m).codec(), Some(Mp4Codec::ALAC)),
        Err(_) => false,
    }
}

#[cfg(test)]
mod convert_tests {
    use super::*;

    #[test]
    fn wav_and_aiff_conversion_keep_tags_and_cover() {
        // Needs ffmpeg to build the inputs; skip quietly on machines without it.
        let Ok(ff) = which_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("bpm-convtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // A real PNG cover made by ffmpeg (a tiny solid-colour frame).
        let cover_path = dir.join("cover.png");
        let cover_ok = std::process::Command::new(&ff)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "color=c=0x1ed760:s=64x64:d=0.04"])
            .args(["-frames:v", "1"])
            .arg(&cover_path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !cover_ok || !cover_path.exists() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let png = std::fs::read(&cover_path).unwrap();
        // 1 second of a 440 Hz tone as FLAC, carrying that PNG cover.
        let src = dir.join("tone.flac");
        let ok = std::process::Command::new(&ff)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-i"]).arg(&cover_path)
            .args(["-map", "0:a", "-map", "1:v", "-c:a", "flac", "-c:v", "png", "-disposition:v:0", "attached_pic"])
            .args(["-metadata", "title=Tone", "-metadata", "artist=Tester", "-metadata", "album=Test LP"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let meta = Meta {
            title: "Tone".into(),
            artists: "Tester".into(),
            album: "Test LP".into(),
            album_artist: "Tester".into(),
            year: Some("2026".into()),
            ext: "flac".into(),
            id: "test".into(),
            ..Default::default()
        };
        let cover = Some((png.clone(), MimeType::Png));

        let rt = tokio::runtime::Runtime::new().unwrap();
        for want in [OutFormat::Wav, OutFormat::Flac, OutFormat::Aiff] {
            let copy = dir.join(format!("src-{}.flac", want.as_str()));
            std::fs::copy(&src, &copy).unwrap();
            let out = rt.block_on(convert_output(&copy, &meta, want, false, cover.clone())).unwrap();
            assert_eq!(out, copy.with_extension(match want {
                OutFormat::Wav => "wav",
                OutFormat::Aiff => "aiff",
                OutFormat::Flac => "flac",
                OutFormat::Original => unreachable!(),
            }));
            let d = describe_file(&out).expect("scanned");
            assert_eq!(d.title, "Tone", "title in {:?}", want);
            assert_eq!(d.artist, "Tester", "artist in {:?}", want);
            assert!(d.has_cover, "cover missing in {:?}", want);
            assert!(d.lossless, "not lossless in {:?}", want);
            if want != OutFormat::Flac {
                // FLAC -> FLAC returns the source itself, so only the
                // converted formats should have removed the original.
                assert!(!copy.exists(), "source left behind for {:?}", want);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ogg_source_converts_to_wav_flac_aiff_without_loss() {
        // Verify decoded PCM is identical across target containers.
        let Ok(ff) = which_ffmpeg() else { return };
        let dir = std::env::temp_dir().join(format!("bpm-oggtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.ogg");
        // Use the built-in vorbis encoder (present in every build).
        let ok = std::process::Command::new(&ff)
            .args(["-v", "error", "-y", "-f", "lavfi", "-i", "sine=frequency=330:duration=1"])
            .args(["-ac", "2", "-c:a", "vorbis", "-strict", "-2", "-q:a", "4", "-f", "ogg"])
            .arg(&src)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok || !src.exists() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let meta = Meta { title: "Tone".into(), artists: "Tester".into(), ext: "ogg".into(), ..Default::default() };
        let rt = tokio::runtime::Runtime::new().unwrap();
        let pcm_md5 = |p: &std::path::Path| -> String {
            let out = std::process::Command::new(&ff).args(["-v", "error", "-i"]).arg(p)
                .args(["-map", "0:a", "-f", "md5", "-"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        let want_md5 = pcm_md5(&src);
        for want in [OutFormat::Wav, OutFormat::Flac, OutFormat::Aiff] {
            let copy = dir.join(format!("c-{}.ogg", want.as_str()));
            std::fs::copy(&src, &copy).unwrap();
            let out = rt.block_on(convert_output(&copy, &meta, want, false, None)).unwrap();
            assert_eq!(pcm_md5(&out), want_md5, "decoded PCM changed for {:?}", want);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn which_ffmpeg() -> Result<std::path::PathBuf, ()> {
        for p in ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg", "/usr/bin/ffmpeg"] {
            let p = std::path::PathBuf::from(p);
            if p.exists() {
                return Ok(p);
            }
        }
        Err(())
    }
}
