//! bpm — local media sync daemon.
//!
//! Exposes a loopback HTTP control plane that mirrors catalog metadata and
//! writes the corresponding media objects to the local output directory.

mod source_b;
mod engine;

/// Embedded IPC worker source; materialised to the config directory at startup.
const WORKER_SRC: &str = include_str!("../scripts/b_worker.py");

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use clap::{Parser, Subcommand};
use librespot::core::authentication::Credentials;
use librespot::core::cache::Cache;
use librespot::core::config::SessionConfig;
use librespot::core::{Session, SpotifyUri as RefUri};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;

const DEFAULT_OUT: &str = "~/Music/BPM";

#[derive(Parser)]
#[command(name = "bpm", about = "Local media sync daemon", version)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    /// Output directory
    #[arg(long, global = true)]
    out: Option<String>,
    /// Output container: original, wav, flac, aiff
    #[arg(long, global = true, default_value = "original")]
    format: String,
    /// Loopback port
    #[arg(long, global = true, default_value_t = 7891)]
    port: u16,
}

#[derive(Subcommand)]
enum Cmd {
    /// Start the server (default)
    Serve {
        /// Don't open the browser automatically
        #[arg(long)]
        no_open: bool,
    },
    /// Authenticate and persist the session credentials
    Login,
    /// Sync a catalog URI reference
    Get { url: String },
    /// Print local state (sign-in, output path, cooldown)
    Status,
    /// Print the output directory
    Outdir,
    /// Print the installed version
    Version,
    /// Handle a bpm:// URL (used as macOS URL handler)
    Url { url: String },
    /// Install the auxiliary Python runtime into the config directory
    SetupSource,
}

fn config_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs_home().join(".config"));
    base.join("bpm")
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
}

fn out_dir(cli_out: &Option<String>) -> PathBuf {
    match cli_out {
        Some(p) => expand_tilde(p),
        None => match std::env::var("BPM_OUT") {
            Ok(p) if !p.is_empty() => expand_tilde(&p),
            _ => expand_tilde(DEFAULT_OUT),
        },
    }
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        dirs_home().join(rest)
    } else {
        PathBuf::from(p)
    }
}

fn cache() -> Cache {
    Cache::new(Some(config_dir()), None::<PathBuf>, None::<PathBuf>, None::<u64>)
        .expect("create credential cache dir")
}

/// Stable per-install device id (desktop clients keep one device id, not a
/// new random UUID on every launch).
fn device_id() -> String {
    let path = config_dir().join("device-id");
    if let Ok(v) = std::fs::read_to_string(&path) {
        let v = v.trim().to_string();
        if v.len() == 40 && v.chars().all(|c| c.is_ascii_hexdigit()) {
            return v;
        }
    }
    let _ = std::fs::create_dir_all(config_dir());
    // 20 random bytes, hex-encoded: same shape as the desktop device id.
    let mut raw = [0u8; 20];
    let _ = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut raw));
    let id: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    let _ = std::fs::write(&path, &id);
    id
}

fn make_session() -> Session {
    let mut cfg = SessionConfig::default();
    cfg.device_id = device_id();
    Session::new(cfg, Some(cache()))
}

fn cached_credentials() -> Option<Credentials> {
    cache().credentials()
}

/// Loopback ports and scopes the desktop client uses for the authorization
/// code flow. Trying them in the same order keeps the request shape familiar.
const OAUTH_PORTS: &[u16] = &[
    4381, 4382, 4383, 4384, 4385, 4386, 4387, 4388, 4389, 4390, 8080, 8081, 8082, 8443,
];
const OAUTH_SCOPES: &[&str] = &[
    "streaming", "user-read-private", "user-read-email", "user-read-currently-playing",
    "user-read-playback-state", "user-modify-playback-state", "user-read-playback-position",
    "user-read-recently-played", "user-top-read", "user-follow-read", "user-follow-modify",
    "user-library-read", "user-library-modify", "playlist-read-private",
    "playlist-read-collaborative", "playlist-modify-public", "playlist-modify-private",
    "ugc-image-upload", "app-remote-control",
];

/// Runs the interactive OAuth flow on a loopback redirect. Call from a blocking thread.
fn oauth_login_blocking() -> Result<Credentials, String> {
    let cfg = SessionConfig::default();
    let mut last_err = String::new();
    for port in OAUTH_PORTS {
        let redirect = format!("http://127.0.0.1:{port}/login");
        let client = match librespot::oauth::OAuthClientBuilder::new(
            &cfg.client_id,
            &redirect,
            OAUTH_SCOPES.to_vec(),
        )
        .open_in_browser()
        .build()
        {
            Ok(c) => c,
            Err(e) => {
                last_err = format!("OAuth init failed: {e}");
                continue;
            }
        };
        match client.get_access_token() {
            Ok(token) => return Ok(Credentials::with_access_token(token.access_token)),
            Err(e) => {
                let msg = format!("{e}");
                if msg.contains("bind") || msg.to_ascii_lowercase().contains("address") {
                    last_err = format!("sign-in failed: {msg}");
                    continue;
                }
                return Err(format!("sign-in failed: {msg}"));
            }
        }
    }
    Err(if last_err.is_empty() { "sign-in failed".to_string() } else { last_err })
}

/// Returns an authenticated client session, running the auth flow if no cached token exists.
async fn connect_session() -> Result<Session, String> {
    let session = make_session();
    let creds = match cached_credentials() {
        Some(c) => c,
        None => {
            let c = tokio::task::spawn_blocking(oauth_login_blocking)
                .await
                .map_err(|e| format!("login task: {e}"))??;
            c
        }
    };
    session
        .connect(creds, true)
        .await
        .map_err(|e| format!("session connect failed: {e}"))?;
    Ok(session)
}

// ------------------------------------------------------------------ app state

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Job {
    id: u64,
    url: String,
    title: String,
    /// source identifier
    #[serde(default)]
    service: String,
    /// queued | running | waiting | done | failed | partial | cancelled
    status: String,
    lines: Vec<String>,
    /// transient per-item status note
    note: String,
    /// Requested container id (original | wav | flac | aiff)
    #[serde(default)]
    format: String,
    done: usize,
    total: usize,
    started: u64,
    finished: u64,
}

/// Persisted runtime configuration (config directory, settings.json).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Settings {
    /// Default container for source A: original | wav | flac | aiff
    #[serde(default = "d_source_a_fmt")]
    source_a_format: String,
    /// Default container for source B: wav | flac | aiff | original
    #[serde(default = "d_source_b_fmt")]
    source_b_format: String,
    /// Output directory override; empty uses the compiled default.
    #[serde(default)]
    out_dir: String,
    /// Prefer lossless codec when both codec classes are offered.
    #[serde(default = "d_true")]
    source_b_lossless: bool,
    /// Retain the source container alongside the converted output.
    #[serde(default)]
    keep_original_source_b: bool,
}

fn d_source_a_fmt() -> String { "original".into() }
fn d_source_b_fmt() -> String { "wav".into() }
fn d_true() -> bool { true }

impl Default for Settings {
    fn default() -> Self {
        Settings {
            source_a_format: d_source_a_fmt(),
            source_b_format: d_source_b_fmt(),
            out_dir: String::new(),
            source_b_lossless: true,
            keep_original_source_b: false,
        }
    }
}

impl Settings {
    fn path() -> PathBuf {
        config_dir().join("settings.json")
    }
    fn load() -> Settings {
        std::fs::read_to_string(Self::path())
            .ok()
            .and_then(|t| serde_json::from_str::<Settings>(&t).ok())
            .map(Self::sanitize)
            .unwrap_or_default()
    }
    fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(t) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(Self::path(), t);
        }
    }
    /// Clamp fields to the accepted value sets.
    fn sanitize(mut self) -> Self {
        let ok = |v: &str, allowed: &[&str], d: &str| {
            let v = v.trim().to_ascii_lowercase();
            if allowed.contains(&v.as_str()) { v } else { d.to_string() }
        };
        self.source_a_format = ok(&self.source_a_format, &["original", "wav", "flac", "aiff"], "original");
        self.source_b_format = ok(&self.source_b_format, &["original", "wav", "flac", "aiff"], "wav");
        self.out_dir = self.out_dir.trim().to_string();
        self
    }
    fn out_path(&self, fallback: &Path) -> PathBuf {
        if self.out_dir.is_empty() {
            fallback.to_path_buf()
        } else {
            expand_tilde(&self.out_dir)
        }
    }
    fn source_a_out(&self) -> engine::OutFormat {
        engine::OutFormat::from_str(&self.source_a_format)
    }
    fn source_b_out(&self) -> engine::OutFormat {
        engine::OutFormat::from_str(&self.source_b_format)
    }
}

/// Build version string (from CARGO_PKG_VERSION).
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const REPO: &str = "tylerhayes18/BPM";

/// Background release-check interval, seconds (6 requests/hour).
const UPDATE_EVERY_SECS: u64 = 600;
/// Minimum interval between page-triggered release checks, seconds.
const UPDATE_PAGE_SECS: u64 = 60;

/// Cached release metadata.
#[derive(Debug, Clone, Default)]
struct UpdateInfo {
    latest: String,
    url: String,
    notes: String,
    checked_at: u64,
    error: String,
}

#[derive(Clone)]
struct AppState {
    session: Arc<tokio::sync::OnceCell<Session>>,
    jobs: Arc<Mutex<Vec<Job>>>,
    /// Fallback output directory when settings.out_dir is empty.
    out: PathBuf,
    settings: Arc<Mutex<Settings>>,
    /// Worker channel for source A jobs.
    tx: mpsc::UnboundedSender<(u64, String, engine::OutFormat)>,
    /// Worker channel for source B jobs (independent queue).
    source_b_tx: mpsc::UnboundedSender<(u64, String, engine::OutFormat)>,
    login_state: Arc<Mutex<Option<String>>>,
    source_b: Arc<source_b::SourceB>,
    source_b_login: Arc<Mutex<Option<String>>>,
    update: Arc<Mutex<UpdateInfo>>,
}

impl AppState {
    /// Resolved output directory (settings override the CLI default).
    fn out_dir(&self) -> PathBuf {
        self.settings.lock().unwrap().out_path(&self.out)
    }
}

fn now_ts() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_job(state: &AppState, url: &str, title: &str) -> u64 {
    let mut jobs = state.jobs.lock().unwrap();
    let id = jobs.iter().map(|j| j.id).max().unwrap_or(0) + 1;
    jobs.push(Job {
        id,
        url: url.to_string(),
        title: title.to_string(),
        service: service_of(url).to_string(),
        status: "queued".into(),
        lines: Vec::new(),
        note: String::new(),
        format: String::new(),
        done: 0,
        total: 0,
        started: 0,
        finished: 0,
    });
    drop(jobs);
    save_jobs(state);
    id
}

fn with_job(state: &AppState, id: u64, f: impl FnOnce(&mut Job)) {
    if let Some(j) = state.jobs.lock().unwrap().iter_mut().find(|j| j.id == id) {
        f(j);
    }
}

fn push_line(state: &AppState, id: u64, line: String) {
    with_job(state, id, |j| {
        // Collapse consecutive progress lines of the same class.
        if let Some(last) = j.lines.last() {
            if last.starts_with("⏳") && line.starts_with("⏳") {
                *j.lines.last_mut().unwrap() = line;
                return;
            }
        }
        j.lines.push(line);
        if j.lines.len() > 300 {
            j.lines.drain(0..j.lines.len() - 300);
        }
    });
    save_jobs(state);
}

fn set_status(state: &AppState, id: u64, status: &str) {
    with_job(state, id, |j| {
        j.status = status.to_string();
        if status == "running" && j.started == 0 {
            j.started = now_ts();
        }
        if matches!(status, "done" | "failed" | "partial" | "cancelled") {
            j.finished = now_ts();
        }
        if status != "waiting" && status != "running" {
            j.note.clear();
        }
    });
    save_jobs(state);
}

fn bump_progress(state: &AppState, id: u64, done: usize, total: usize) {
    with_job(state, id, |j| {
        j.done = done;
        j.total = total;
    });
}

fn jobs_state_path() -> PathBuf {
    config_dir().join("jobs.json")
}

fn save_jobs(state: &AppState) {
    let jobs = state.jobs.lock().unwrap().clone();
    // Retain a bounded window of job records on disk.
    let keep: Vec<&Job> = jobs.iter().rev().take(60).collect();
    let data = serde_json::to_string(&keep).unwrap_or_else(|_| "[]".into());
    let _ = std::fs::write(jobs_state_path(), data);
}

fn load_jobs(state: &AppState) {
    let Ok(text) = std::fs::read_to_string(jobs_state_path()) else { return };
    let Ok(mut jobs) = serde_json::from_str::<Vec<Job>>(&text) else { return };
    // Re-enqueue records left in a non-terminal state by a previous process.
    let mut retry: Vec<(u64, String, engine::OutFormat)> = Vec::new();
    for j in jobs.iter_mut() {
        if matches!(j.status.as_str(), "queued" | "running" | "waiting") {
            j.status = "queued".into();
            j.note.clear();
            let want = if j.format.is_empty() {
                engine::OutFormat::Original
            } else {
                engine::OutFormat::from_str(&j.format)
            };
            retry.push((j.id, j.url.clone(), want));
        }
    }
    *state.jobs.lock().unwrap() = jobs;
    for (id, url, want) in retry {
        let _ = send_job(state, id, url, want);
    }
}

/// Dispatch a job record to the worker channel for its source.
fn send_job(state: &AppState, id: u64, url: String, want: engine::OutFormat) -> Result<(), ()> {
    let is_source_b = service_of(&url) == "sb";
    let tx = if is_source_b { &state.source_b_tx } else { &state.tx };
    tx.send((id, url, want)).map_err(|_| ())
}

/// Classifies a URI reference by source.
fn service_of(url: &str) -> &'static str {
    let u = url.trim().to_ascii_lowercase();
    if u.starts_with("sb:") || u.contains("music.apple.com") || u.contains("classical.music.apple.com") {
        "sb"
    } else {
        "sa"
    }
}

// ------------------------------------------------------------------ job runner

async fn run_job(state: AppState, id: u64, url: String, want: engine::OutFormat) {
    // The client session is created asynchronously at startup; wait briefly
    // before failing a job that arrived before the handshake completed.
    let mut waited = 0u32;
    let session = loop {
        if let Some(s) = state.session.get() {
            break s.clone();
        }
        if waited == 0 {
            push_line(&state, id, "→ Opening session…".into());
        }
        if waited >= 60 {
            set_status(&state, id, "failed");
            push_line(&state, id, "❌ No active session. Sign in from the header, then retry the reference.".into());
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        waited += 1;
    };
    let uri: RefUri = match engine::parse_url(&url) {
        Some(u) => u,
        None => {
            set_status(&state, id, "failed");
            push_line(&state, id, format!("❌ Invalid reference: {url}"));
            return;
        }
    };
    if engine::is_cancelled() {
        set_status(&state, id, "cancelled");
        push_line(&state, id, "■ Cancelled.".into());
        return;
    }
    set_status(&state, id, "running");
    push_line(&state, id, "→ Resolving link…".into());
    let (title, items) = match engine::resolve(&session, &uri).await {
        Ok(x) => x,
        Err(e) => {
            set_status(&state, id, "failed");
            push_line(&state, id, format!("❌ Could not resolve link: {e}"));
            return;
        }
    };
    with_job(&state, id, |j| {
        j.title = title.clone();
        j.total = items.len();
    });
    push_line(&state, id, format!("{title} — {} track(s)", items.len()));
    if items.is_empty() {
        set_status(&state, id, "failed");
        push_line(&state, id, "❌ No transferable items in that reference.".into());
        return;
    }
    let out = state.out_dir();
    let mut ok = 0usize;
    let mut fail = 0usize;
    let mut cancelled = false;
    for (i, it) in items.iter().enumerate() {
        if engine::is_cancelled() {
            cancelled = true;
            break;
        }
        bump_progress(&state, id, i, items.len());
        with_job(&state, id, |j| {
            j.note = format!("{}/{}", i + 1, items.len());
        });
        let st = state.clone();
        let jid = id;
        let notify = move |m: &str| {
            let granted = m.starts_with("key accepted");
            let line = if granted { format!("{m}") } else { format!("⏳ {m}") };
            push_line(&st, jid, line);
            with_job(&st, jid, |j| {
                if granted {
                    j.status = "running".into();
                    j.note = "transferring".into();
                } else {
                    j.note = "waiting".into();
                    if j.status == "running" {
                        j.status = "waiting".into();
                    }
                }
            });
        };
        let result = engine::download_uri_str(&session, &it.uri, &out, want, &notify).await;
        with_job(&state, id, |j| {
            j.status = "running".into();
        });
        match result {
            Ok(msg) => {
                ok += 1;
                push_line(&state, id, format!("[{}/{}] {msg}", i + 1, items.len()));
            }
            Err(e) if e == "CANCELLED" => {
                cancelled = true;
                break;
            }
            Err(e) => {
                fail += 1;
                push_line(
                    &state,
                    id,
                    format!("[{}/{}] ❌ {} — {}: {}", i + 1, items.len(), it.artist, it.title, e),
                );
            }
        }
        bump_progress(&state, id, i + 1, items.len());
    }
    let status = if cancelled {
        "cancelled"
    } else if fail == 0 {
        "done"
    } else if ok > 0 {
        "partial"
    } else {
        "failed"
    };
    set_status(&state, id, status);
    push_line(
        &state,
        id,
        format!("{ok} completed, {fail} failed{}", if cancelled { ", cancelled" } else { "" }),
    );
}

async fn worker(state: AppState, mut rx: mpsc::UnboundedReceiver<(u64, String, engine::OutFormat)>) {
    while let Some((id, url, want)) = rx.recv().await {
        engine::clear_cancel();
        run_job(state.clone(), id, url, want).await;
    }
}

/// Worker loop for source B jobs.
async fn source_b_worker(state: AppState, mut rx: mpsc::UnboundedReceiver<(u64, String, engine::OutFormat)>) {
    while let Some((id, url, want)) = rx.recv().await {
        run_source_b_job(state.clone(), id, url, want).await;
    }
}

// ------------------------------------------------------------------ source B

/// Maps IPC worker events into the job log and session state.
fn spawn_source_b_event_pump(state: AppState) {
    let mut rx = state.source_b.subscribe();
    tokio::spawn(async move {
        // Query the worker status once at startup to pick up a cached session.
        loop {
            match rx.recv().await {
                Ok(ev) => handle_source_b_event(&state, &ev),
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
    });
}

fn handle_source_b_event(state: &AppState, ev: &Value) {
    let name = ev.get("event").and_then(|x| x.as_str()).unwrap_or("");
    match name {
        "bridge_exited" => {
            log::info!("source B worker exited");
        }
        "login_need_credentials" => {
            *state.source_b_login.lock().unwrap() = Some("need_credentials".into());
        }
        "login_need_2fa" => {
            *state.source_b_login.lock().unwrap() = Some("need_2fa".into());
        }
        "login_done" => {
            *state.source_b_login.lock().unwrap() = Some("done".into());
        }
        "login_error" => {
            let msg = ev.get("message").and_then(|x| x.as_str()).unwrap_or("sign-in failed");
            *state.source_b_login.lock().unwrap() = Some(format!("error: {msg}"));
        }
        "download_plan" | "download_item" | "download_done_item" | "download_item_error"
        | "download_finished" | "download_error" | "download_progress" => {
            let Some(id) = ev.get("id").and_then(|x| x.as_u64()) else { return };
            match name {
                "download_plan" => {
                    if let Some(t) = ev.get("total").and_then(|x| x.as_u64()) {
                        with_job(state, id, |j| j.total = t as usize);
                    }
                }
                "download_item" => {
                    let idx = ev.get("index").and_then(|x| x.as_u64()).unwrap_or(0);
                    let total = ev.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
                    let title = ev.get("title").and_then(|x| x.as_str()).unwrap_or("");
                    let artist = ev.get("artist").and_then(|x| x.as_str()).unwrap_or("");
                    with_job(state, id, |j| {
                        j.total = total as usize;
                        j.done = idx.saturating_sub(1) as usize;
                        j.note = format!("{idx}/{total}");
                    });
                    push_line(state, id, format!("[{idx}/{total}] → {artist} — {title}"));
                }
                "download_progress" => {
                    let stage = ev.get("stage").and_then(|x| x.as_str()).unwrap_or("");
                    let st = ev.get("state").and_then(|x| x.as_str()).unwrap_or("");
                    if st == "started" && !stage.is_empty() && stage != "downloading" {
                        // keep the note quiet; detailed stages are noisy
                    }
                }
                "download_done_item" => {
                    let idx = ev.get("index").and_then(|x| x.as_u64()).unwrap_or(0);
                    let total = ev.get("total").and_then(|x| x.as_u64()).unwrap_or(0);
                    let title = ev.get("title").and_then(|x| x.as_str()).unwrap_or("");
                    let artist = ev.get("artist").and_then(|x| x.as_str()).unwrap_or("");
                    let status = ev.get("status").and_then(|x| x.as_str()).unwrap_or("downloaded");
                    let codec = ev.get("codec").and_then(|x| x.as_str()).unwrap_or("");
                    let bytes = ev.get("bytes").and_then(|x| x.as_u64()).unwrap_or(0);
                    let mut total = total;
                    with_job(state, id, |j| {
                        j.done = idx as usize;
                        if total > 0 { j.total = total as usize; }
                        else { total = j.total as u64; }
                    });
                    let fmt = ev.get("format").and_then(|x| x.as_str()).unwrap_or("");
                    let label = if codec.is_empty() && status == "skipped" {
                        // Present on disk; transfer skipped by the worker.
                        "already present".to_string()
                    } else {
                        let base = match codec {
                            "alac-hires" => "ALAC hi-res",
                            "alac-lossless" | "alac" => "ALAC lossless",
                            "aac" => "AAC 256k",
                            other if !other.is_empty() => other,
                            _ => "audio",
                        };
                        if matches!(fmt, "wav" | "flac" | "aiff") {
                            format!("{base} → {}", fmt.to_ascii_uppercase())
                        } else {
                            base.to_string()
                        }
                    };
                    let mark = if status == "skipped" { "⏭" } else { "✓" };
                    push_line(
                        state,
                        id,
                        format!("[{idx}/{total}] {mark} {artist} — {title} [{label}] ({:.1} MB)", bytes as f64 / 1_048_576.0),
                    );
                }
                "download_item_error" => {
                    let idx = ev.get("index").and_then(|x| x.as_u64()).unwrap_or(0);
                    let title = ev.get("title").and_then(|x| x.as_str()).unwrap_or("");
                    let err = ev.get("error").and_then(|x| x.as_str()).unwrap_or("failed");
                    push_line(state, id, format!("[{idx}] ❌ {title}: {err}"));
                }
                "download_finished" => {
                    let done = ev.get("done").and_then(|x| x.as_u64()).unwrap_or(0);
                    let failed = ev.get("failed").and_then(|x| x.as_u64()).unwrap_or(0);
                    let status = if failed == 0 { "done" } else if done > 0 { "partial" } else { "failed" };
                    set_status(state, id, status);
                    push_line(state, id, format!("{done} completed, {failed} failed"));
                }
                "download_error" => {
                    let err = ev.get("error").and_then(|x| x.as_str()).unwrap_or("failed");
                    set_status(state, id, "failed");
                    push_line(state, id, format!("❌ {err}"));
                }
                _ => {}
            }
        }
        _ => {}
    }
}

/// Runs a source B job: ensures the IPC worker is running and submits the request.
async fn run_source_b_job(state: AppState, id: u64, url: String, want: engine::OutFormat) {
    if !state.source_b.python().exists() {
        set_status(&state, id, "failed");
        push_line(&state, id, "❌ Source B runtime is still provisioning. Wait a moment and retry.".into());
        return;
    }
    if let Err(e) = state.source_b.ensure_running().await {
        set_status(&state, id, "failed");
        push_line(&state, id, format!("❌ Source B worker: {e}"));
        return;
    }
    // Require an authenticated session before resolving.
    match state.source_b.call("status", json!({})).await {
        Ok(st) => {
            let authed = st.get("authed").and_then(|x| x.as_bool()).unwrap_or(false);
            if !authed {
                set_status(&state, id, "failed");
                push_line(&state, id, "❌ No active source B session. Sign in on the Source B tab, then retry.".into());
                return;
            }
        }
        Err(e) => {
            set_status(&state, id, "failed");
            push_line(&state, id, format!("❌ Source B: {e}"));
            return;
        }
    }
    set_status(&state, id, "running");
    push_line(&state, id, "→ Resolving reference…".into());
    let want_s = want.as_str();
    let urls = vec![url.clone()];
    let (lossless, keep_original) = {
        let s = state.settings.lock().unwrap();
        (s.source_b_lossless, s.keep_original_source_b)
    };
    let codecs: Vec<&str> = if lossless { vec!["alac", "aac"] } else { vec!["aac"] };
    match state
        .source_b
        .call(
            "download",
            json!({
                "job": id,
                "urls": urls,
                "out": state.out_dir().display().to_string(),
                "want": want_s,
                "codecs": codecs,
                "keep_original": keep_original,
            }),
        )
        .await
    {
        Ok(_) => {}
        Err(e) => {
            set_status(&state, id, "failed");
            push_line(&state, id, format!("❌ Source B: {e}"));
        }
    }
}

// ------------------------------------------------------------------ web API

async fn api_jobs(State(st): State<AppState>) -> Json<Value> {
    let jobs = st.jobs.lock().unwrap().clone();
    let (rem, streak, paused) = engine::rate_state();
    Json(json!({
        "jobs": jobs,
        "rate_limit": { "waiting": paused, "seconds": rem, "streak": streak },
    }))
}

#[derive(Deserialize)]
struct DownloadReq {
    url: String,
    /// Requested container id or "default"
    #[serde(default)]
    format: Option<String>,
}

async fn api_download(State(st): State<AppState>, Json(req): Json<DownloadReq>) -> Json<Value> {
    let requested = req.format.as_deref().map(|f| f.trim().to_ascii_lowercase());
    let settings = st.settings.lock().unwrap().clone();
    // Split the input on whitespace into individual URI references.
    let mut ids = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    for raw in req.url.split_whitespace() {
        let p = raw.trim().trim_matches(|c| c == '<' || c == '>');
        if !p.is_empty() {
            parts.push(p.to_string());
        }
    }
    for part in parts {
        let is_source_b = service_of(&part) == "sb";
        if is_source_b {
            if !valid_source_b_link(&part) {
                let id = new_job(&st, &part, &part);
                set_status(&st, id, "failed");
                push_line(&st, id, format!("❌ Invalid source B reference: {part}"));
                ids.push(id);
                continue;
            }
        } else if engine::parse_url(&part).is_none() {
            let id = new_job(&st, &part, &part);
            set_status(&st, id, "failed");
            push_line(&st, id, format!("❌ Invalid reference: {part}"));
            ids.push(id);
            continue;
        }
        // Seed the job title from the URI where possible.
        let title = if is_source_b { source_b_friendly_title(&part) } else { friendly_title(&part) };
        // Resolve container: explicit request value, else the source default.
        let want = match requested.as_deref() {
            Some(f) if f != "default" && !f.is_empty() => engine::OutFormat::from_str(f),
            _ => if is_source_b { settings.source_b_out() } else { settings.source_a_out() },
        };
        let id = new_job(&st, &part, &title);
        with_job(&st, id, |j| j.format = want.as_str().to_string());
        let _ = send_job(&st, id, part, want);
        ids.push(id);
    }
    Json(json!({ "ids": ids }))
}

/// Validates the shape of a source B reference before enqueueing.
fn valid_source_b_link(link: &str) -> bool {
    let u = link.trim();
    if let Some(rest) = u.strip_prefix("sb:") {
        if rest == "libsongs" || rest.starts_with("libplaylist:") {
            return true;
        }
        return !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit());
    }
    u.starts_with("https://music.apple.com/")
        || u.starts_with("https://classical.music.apple.com/")
        || u.starts_with("http://music.apple.com/")
}

fn source_b_friendly_title(link: &str) -> String {
    if let Some(rest) = link.trim().strip_prefix("sb:") {
        return format!("item {rest}");
    }
    let parts: Vec<&str> = link.split('/').filter(|x| !x.is_empty()).collect();
    if let Some(i) = parts.iter().position(|p| matches!(*p, "album" | "playlist" | "song" | "artist")) {
        return format!("{} {}", parts[i], parts.get(i + 1).copied().unwrap_or(""));
    }
    "reference".into()
}

fn friendly_title(link: &str) -> String {
    match engine::parse_url(link) {
        Some(RefUri::Track { id }) => format!("track {}", id.to_base62().unwrap_or_default()),
        Some(RefUri::Album { id }) => format!("album {}", id.to_base62().unwrap_or_default()),
        Some(RefUri::Playlist { id, .. }) => format!("playlist {}", id.to_base62().unwrap_or_default()),
        Some(RefUri::Artist { id }) => format!("artist {}", id.to_base62().unwrap_or_default()),
        _ => link.to_string(),
    }
}

async fn api_cancel(State(st): State<AppState>) -> Json<Value> {
    engine::request_cancel();
    st.source_b.send("cancel", json!({})).await.ok();
    Json(json!({"ok": true}))
}

async fn api_resume(State(_st): State<AppState>) -> Json<Value> {
    engine::resume_now();
    Json(json!({"ok": true, "message": "Resumed"}))
}

async fn api_login(State(st): State<AppState>) -> Json<Value> {
    if st.session.get().is_some() {
        return Json(json!({"ok": true, "message": "Already signed in"}));
    }
    {
        let mut l = st.login_state.lock().unwrap();
        if l.as_deref() == Some("pending") {
            return Json(json!({"ok": true, "message": "Sign-in already in progress — finish in your browser"}));
        }
        *l = Some("pending".into());
    }
    let session_cell = st.session.clone();
    let login_state = st.login_state.clone();
    tokio::spawn(async move {
        let res = connect_session().await;
        match res {
            Ok(s) => {
                let _ = session_cell.set(s);
                *login_state.lock().unwrap() = Some("done".into());
            }
            Err(e) => {
                *login_state.lock().unwrap() = Some(format!("error: {e}"));
                log::error!("login: {e}");
            }
        }
    });
    Json(json!({"ok": true, "message": "Opened sign-in in your browser. Approve it, then come back."}))
}

async fn api_library(State(st): State<AppState>) -> Json<Value> {
    let Some(session) = st.session.get() else {
        return Json(json!({"ok": false, "error": "Not signed in yet", "items": []}));
    };
    match engine::library(session).await {
        Ok(items) => Json(json!({"ok": true, "items": items})),
        Err(e) => Json(json!({"ok": false, "error": e, "items": []})),
    }
}

async fn api_status(State(st): State<AppState>) -> Json<Value> {
    let authed = st.session.get().is_some();
    let login = st.login_state.lock().unwrap().clone();
    let (rem, streak, paused) = engine::rate_state();
    let update = {
        let u = st.update.lock().unwrap().clone();
        update_json(&u)
    };
    Json(json!({
        "authed": authed,
        "login": login,
        "out": st.out_dir().display().to_string(),
        "rate_limit": { "waiting": paused, "seconds": rem, "streak": streak },
        "version": APP_VERSION,
        "update": update,
    }))
}

#[derive(Deserialize)]
struct PreviewReq {
    url: String,
}

/// Returns catalog metadata (title, artwork, item list) for a reference without transferring media.
async fn api_preview(State(st): State<AppState>, Query(q): Query<PreviewReq>) -> Json<Value> {
    let Some(session) = st.session.get() else {
        return Json(json!({"ok": false, "error": "Not signed in yet"}));
    };
    let Some(uri) = engine::parse_url(&q.url) else {
        return Json(json!({"ok": false, "error": "Invalid reference"}));
    };
    match engine::resolve(session, &uri).await {
        Ok((title, items)) => {
            let kind = if uri.item_type() == "unknown" { "liked" } else { uri.item_type() };
            let cover = items.iter().find_map(|i| i.cover.clone());
            // Annotate items whose identifier is already present in the local index.
            let out_dir = st.out_dir();
            let have: std::collections::HashSet<String> =
                tokio::task::spawn_blocking(move || engine::scan_files(&out_dir))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| f.id)
                    .filter(|id| !id.is_empty())
                    .collect();
            let items: Vec<Value> = items
                .iter()
                .map(|it| {
                    let mut v = serde_json::to_value(it).unwrap_or_else(|_| json!({}));
                    if let Some(o) = v.as_object_mut() {
                        o.insert("downloaded".into(), json!(have.contains(&it.id)));
                    }
                    v
                })
                .collect();
            let downloaded = items
                .iter()
                .filter(|v| v.get("downloaded").and_then(|x| x.as_bool()).unwrap_or(false))
                .count();
            let uri_out = match &uri {
                RefUri::Unknown { kind: k, id } if k == "collection" => {
                    format!("spotify:user:{id}:collection")
                }
                u => u.to_uri().unwrap_or_default(),
            };
            Json(json!({
                "ok": true,
                "kind": kind,
                "title": title,
                "cover": cover,
                "uri": uri_out,
                "downloaded": downloaded,
                "total": items.len(),
                "items": items,
            }))
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

#[derive(Deserialize)]
struct SearchReq {
    q: String,
}

async fn api_search(State(st): State<AppState>, Query(req): Query<SearchReq>) -> Json<Value> {
    let Some(session) = st.session.get() else {
        return Json(json!({"ok": false, "error": "Not signed in yet", "items": []}));
    };
    match engine::search_tracks(session, &req.q, 12).await {
        Ok(items) => Json(json!({"ok": true, "items": items})),
        Err(e) => Json(json!({"ok": false, "error": e, "items": []})),
    }
}

/// Local index of output files.
async fn api_files(State(st): State<AppState>) -> Json<Value> {
    let out = st.out_dir();
    let files = tokio::task::spawn_blocking(move || engine::scan_files(&out))
        .await
        .unwrap_or_default();
    Json(json!({"files": files, "folder": st.out_dir().display().to_string()}))
}

#[derive(Deserialize)]
struct FileReq {
    path: String,
}

fn safe_join(root: &std::path::Path, child: &str) -> Option<PathBuf> {
    let p = PathBuf::from(child);
    let canonical = p.canonicalize().ok()?;
    let rootc = root.canonicalize().ok()?;
    if canonical.starts_with(&rootc) && canonical.is_file() {
        Some(canonical)
    } else {
        None
    }
}

/// Serves a local media object with byte-range support.
async fn api_audio(State(st): State<AppState>, headers: HeaderMap, Query(q): Query<FileReq>) -> Response {
    let path_root = st.out_dir();
    let Some(orig_path) = safe_join(&path_root, &q.path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    // Container/decoder transition: substitute a cached PCM stream when required.
    let path = match maybe_alac_playback_wav(&st, &orig_path).await {
        Some(wav) => wav,
        None => orig_path,
    };
    let Ok(bytes) = tokio::fs::read(&path).await else {
        return (StatusCode::NOT_FOUND, "unreadable").into_response();
    };
    let total = bytes.len() as u64;
    let ctype = match path.extension().and_then(|e| e.to_str()).unwrap_or("") {
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "aiff" | "aif" => "audio/aiff",
        "m4a" | "aac" => "audio/mp4",
        _ => "application/octet-stream",
    };
    // Byte-range request handling
    if let Some(range) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range.strip_prefix("bytes=") {
            let mut parts = spec.split('-');
            let start: u64 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let end: u64 = parts
                .next()
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse().ok())
                .unwrap_or(total.saturating_sub(1));
            if start >= total || start > end {
                return (StatusCode::RANGE_NOT_SATISFIABLE, "range").into_response();
            }
            let end = end.min(total - 1);
            let slice = bytes[start as usize..=end as usize].to_vec();
            return Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, ctype)
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
                .header(header::CONTENT_LENGTH, slice.len())
                .body(Body::from(slice))
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response());
        }
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, total)
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// Returns embedded artwork bytes for a local media object.
async fn api_cover(State(st): State<AppState>, Query(q): Query<FileReq>) -> Response {
    let path_root = st.out_dir();
    let Some(path) = safe_join(&path_root, &q.path) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    let cover = tokio::task::spawn_blocking(move || engine::read_cover(&path))
        .await
        .ok()
        .flatten();
    match cover {
        Some((data, mime)) => Response::builder()
            .header(header::CONTENT_TYPE, mime)
            .header(header::CACHE_CONTROL, "max-age=86400")
            .body(Body::from(data))
            .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
        None => (StatusCode::NO_CONTENT, "").into_response(),
    }
}

/// Reveals a local object in the file manager.
async fn api_reveal(State(st): State<AppState>, Json(req): Json<FileReq>) -> Json<Value> {
    let path_root = st.out_dir();
    if let Some(path) = safe_join(&path_root, &req.path) {
        engine::reveal_file(&path);
        Json(json!({"ok": true}))
    } else {
        Json(json!({"ok": false, "error": "file not found"}))
    }
}

/// Current playback state from the desktop client.
async fn api_now_playing() -> Json<Value> {
    let script = r#"tell application "System Events" to set sp to (name of processes) contains "Spotify"
if sp then
  tell application "Spotify"
    if player state is stopped then return "STOPPED"
    return (spotify url of current track) & "\t" & (artist of current track) & "\t" & (name of current track)
  end tell
else
  return "NOT_RUNNING"
end if"#;
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("osascript").arg("-e").arg(script).output()
    })
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s == "NOT_RUNNING" {
                Json(json!({"ok": false, "error": "Source A desktop client isn't open."}))
            } else if s == "STOPPED" {
                Json(json!({"ok": false, "error": "Nothing is playing in the Source A client."}))
            } else {
                let mut parts = s.splitn(3, '\t');
                let url = parts.next().unwrap_or("").trim().to_string();
                let artist = parts.next().unwrap_or("").trim().to_string();
                let title = parts.next().unwrap_or("").trim().to_string();
                if url.is_empty() {
                    Json(json!({"ok": false, "error": "Couldn't read the current item from the Source A client."}))
                } else {
                    Json(json!({"ok": true, "url": url, "artist": artist, "title": title}))
                }
            }
        }
        _ => Json(json!({"ok": false, "error": "Could not reach the desktop client (allow Automation for bpm if macOS asks)."})),
    }
}

async fn api_quit(State(_st): State<AppState>) -> Json<Value> {
    tokio::spawn(async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        std::process::exit(0);
    });
    Json(json!({"ok": true}))
}

async fn index() -> Html<&'static str> {
    Html(include_str!("ui.html"))
}

fn host_ok(headers: &axum::http::HeaderMap) -> bool {
    // Reject non-loopback Host headers.
    let allowed = ["127.0.0.1", "localhost", "[::1]"];
    match headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok()) {
        Some(h) => {
            let host_only = h.split(':').next().unwrap_or(h);
            allowed.contains(&host_only)
        }
        None => true,
    }
}

async fn guard(
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if !host_ok(req.headers()) {
        return (StatusCode::FORBIDDEN, "forbidden host").into_response();
    }
    next.run(req).await
}

// ------------------------------------------------------------------ source B API

/// Source B runtime state: worker installed/running/session.
async fn api_source_b_status(State(st): State<AppState>) -> Json<Value> {
    let info = st.source_b.info();
    let login = st.source_b_login.lock().unwrap().clone();
    let mut out = json!({
        "venv_ready": info.venv_ready,
        "running": info.running,
        "setting_up": info.setting_up,
        "setup_note": info.setup_note,
        "authed": false,
        "login": login,
    });
    if info.venv_ready {
        // Query the worker; it restores any saved session lazily.
        if let Ok(v) = st.source_b.call("status", json!({})).await {
            out["authed"] = v.get("authed").cloned().unwrap_or(json!(false));
            out["storefront"] = v.get("storefront").cloned().unwrap_or(Value::Null);
            out["subscription"] = v.get("subscription").cloned().unwrap_or(json!(false));
            out["last_error"] = v.get("last_error").cloned().unwrap_or(Value::Null);
            if let Some(l) = v.get("login").and_then(|x| x.as_str()) {
                if l != "done" && login.is_none() {
                    out["login"] = json!(l);
                }
            }
        }
        if out.get("authed").and_then(|x| x.as_bool()) == Some(true) {
            out["login"] = json!("done");
        }
    }
    Json(out)
}

async fn api_source_b_setup(State(st): State<AppState>) -> Json<Value> {
    st.source_b.start_setup();
    Json(json!({"ok": true}))
}

async fn api_source_b_login_start(State(st): State<AppState>) -> Json<Value> {
    if !st.source_b.python().exists() {
        return Json(json!({"ok": false, "error": "Runtime is still provisioning"}));
    }
    *st.source_b_login.lock().unwrap() = Some("pending".into());
    match st.source_b.call("login_start", json!({})).await {
        Ok(_) => Json(json!({"ok": true})),
        Err(e) => {
            *st.source_b_login.lock().unwrap() = Some(format!("error: {e}"));
            Json(json!({"ok": false, "error": e}))
        }
    }
}

#[derive(Deserialize)]
struct SourceBCredReq {
    email: String,
    password: String,
}
async fn api_source_b_login_cred(State(st): State<AppState>, Json(req): Json<SourceBCredReq>) -> Json<Value> {
    *st.source_b_login.lock().unwrap() = Some("pending".into());
    match st.source_b.call("login_cred", json!({"email": req.email, "password": req.password})).await {
        Ok(_) => Json(json!({"ok": true})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

#[derive(Deserialize)]
struct SourceBCodeReq {
    code: String,
}
async fn api_source_b_login_2fa(State(st): State<AppState>, Json(req): Json<SourceBCodeReq>) -> Json<Value> {
    *st.source_b_login.lock().unwrap() = Some("pending".into());
    match st.source_b.call("login_2fa", json!({"code": req.code})).await {
        Ok(_) => Json(json!({"ok": true})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

async fn api_source_b_logout(State(st): State<AppState>) -> Json<Value> {
    let _ = st.source_b.call("logout", json!({})).await;
    *st.source_b_login.lock().unwrap() = None;
    Json(json!({"ok": true}))
}

async fn api_source_b_search(State(st): State<AppState>, Query(req): Query<SearchReq>) -> Json<Value> {
    if !st.source_b.python().exists() {
        return Json(json!({"ok": false, "error": "Runtime is still provisioning", "songs": [], "albums": [], "playlists": [], "artists": []}));
    }
    match st.source_b.call("search", json!({"q": req.q})).await {
        Ok(v) => {
            let mut out = v;
            if let Some(o) = out.as_object_mut() { o.insert("ok".into(), json!(true)); }
            Json(out)
        }
        Err(e) => Json(json!({"ok": false, "error": e, "songs": [], "albums": [], "playlists": [], "artists": []})),
    }
}

async fn api_source_b_preview(State(st): State<AppState>, Query(q): Query<PreviewReq>) -> Json<Value> {
    if !st.source_b.python().exists() {
        return Json(json!({"ok": false, "error": "Runtime is still provisioning"}));
    }
    let url = if q.url.starts_with("sb:") {
        // Normalise a bare identifier into a resource reference.
        let id = q.url.trim_start_matches("sb:");
        format!("sb:{id}")
    } else {
        q.url.clone()
    };
    match st.source_b.call("preview", json!({"url": url})).await {
        Ok(mut v) => {
            // Annotate items already present in the local index.
            let out_dir = st.out_dir();
            let have: std::collections::HashSet<String> =
                tokio::task::spawn_blocking(move || engine::scan_files(&out_dir))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|f| f.id)
                    .filter(|id| !id.is_empty())
                    .collect();
            let items = v.get("items").and_then(|x| x.as_array()).cloned().unwrap_or_default();
            let mut downloaded = 0usize;
            let mut items2 = Vec::new();
            for it in items {
                let id = it.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let d = have.contains(&id);
                if d { downloaded += 1; }
                let mut it = it;
                if let Some(o) = it.as_object_mut() {
                    o.insert("downloaded".into(), json!(d));
                }
                items2.push(it);
            }
            let total = items2.len();
            if let Some(o) = v.as_object_mut() {
                o.insert("items".into(), Value::Array(items2));
                o.insert("downloaded".into(), json!(downloaded));
                o.insert("total".into(), json!(total));
            }
            Json(v)
        }
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

fn v_total(v: &Value) -> usize {
    v.get("items").and_then(|x| x.as_array()).map(|a| a.len()).unwrap_or(0)
}

async fn api_source_b_library(State(st): State<AppState>) -> Json<Value> {
    if !st.source_b.python().exists() {
        return Json(json!({"ok": false, "error": "Runtime is still provisioning"}));
    }
    match st.source_b.call("library", json!({})).await {
        Ok(v) => Json(v),
        Err(e) => Json(json!({"ok": false, "error": e, "playlists": []})),
    }
}

async fn api_source_b_now_playing() -> Json<Value> {
    let script = r#"tell application "System Events" to set m to (name of processes) contains "Music"
if m then
  tell application "Music"
    if player state is stopped then return "STOPPED"
    try
      set t to current track
      return (name of t) & "	" & (artist of t) & "	" & (album of t) & "	" & (duration of t)
    on error
      return "NO_TRACK"
    end try
  end tell
else
  return "NOT_RUNNING"
end if"#;
    let out = tokio::task::spawn_blocking(move || {
        std::process::Command::new("osascript").arg("-e").arg(script).output()
    })
    .await;
    match out {
        Ok(Ok(o)) if o.status.success() => {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if s == "NOT_RUNNING" || s == "STOPPED" || s == "NO_TRACK" {
                Json(json!({"ok": false, "error": "Nothing is playing in Music."}))
            } else {
                let mut parts = s.split('\t');
                Json(json!({
                    "ok": true,
                    "title": parts.next().unwrap_or("").to_string(),
                    "artist": parts.next().unwrap_or("").to_string(),
                    "album": parts.next().unwrap_or("").to_string(),
                }))
            }
        }
        _ => Json(json!({"ok": false, "error": "Could not talk to Music."})),
    }
}

// ------------------------------------------------------------------ settings API

async fn api_settings_get(State(st): State<AppState>) -> Json<Value> {
    let s = st.settings.lock().unwrap().clone();
    Json(json!({
        "source_a_format": s.source_a_format,
        "source_b_format": s.source_b_format,
        "out_dir": s.out_dir,
        "effective_out": st.out_dir().display().to_string(),
        "source_b_lossless": s.source_b_lossless,
        "keep_original_source_b": s.keep_original_source_b,
    }))
}

#[derive(Deserialize)]
struct SettingsPatch {
    #[serde(default)]
    source_a_format: Option<String>,
    #[serde(default)]
    source_b_format: Option<String>,
    #[serde(default)]
    out_dir: Option<String>,
    #[serde(default)]
    source_b_lossless: Option<bool>,
    #[serde(default)]
    keep_original_source_b: Option<bool>,
}

async fn api_settings_set(State(st): State<AppState>, Json(p): Json<SettingsPatch>) -> Json<Value> {
    let mut s = st.settings.lock().unwrap().clone();
    if let Some(v) = p.source_a_format { s.source_a_format = v; }
    if let Some(v) = p.source_b_format { s.source_b_format = v; }
    if let Some(v) = p.out_dir { s.out_dir = v; }
    if let Some(v) = p.source_b_lossless { s.source_b_lossless = v; }
    if let Some(v) = p.keep_original_source_b { s.keep_original_source_b = v; }
    let s = s.sanitize();
    if !s.out_dir.is_empty() {
        let dir = s.out_path(&st.out);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return Json(json!({"ok": false, "error": format!("can't use that folder: {e}")}));
        }
    }
    s.save();
    *st.settings.lock().unwrap() = s.clone();
    // Mirror retained-source option to the IPC worker.
    let _ = st.source_b.send("config", json!({"keep_original": s.keep_original_source_b})).await;
    Json(json!({
        "ok": true,
        "source_a_format": s.source_a_format,
        "source_b_format": s.source_b_format,
        "out_dir": s.out_dir,
        "effective_out": st.out_dir().display().to_string(),
        "source_b_lossless": s.source_b_lossless,
        "keep_original_source_b": s.keep_original_source_b,
    }))
}

/// Cached transcoding path for media objects whose native container is not
/// supported by the audio element; emits an LPCM stream once and reuses it.
async fn maybe_alac_playback_wav(st: &AppState, path: &std::path::Path) -> Option<PathBuf> {
    if path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("m4a")) != Some(true) {
        return None;
    }
    if !engine::is_alac(path) {
        return None;
    }
    // Cache key: content path and modification time.
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta.modified().ok().and_then(|m| m.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
    let key = format!("{:x}-{mtime}", simple_hash(&path.to_string_lossy()));
    let cache_dir = config_dir().join("playback-cache");
    let out = cache_dir.join(format!("{key}.wav"));
    if out.exists() {
        return Some(out);
    }
    std::fs::create_dir_all(&cache_dir).ok()?;
    let tmp = cache_dir.join(format!("{key}.part.wav"));
    let ok = if let Some(ff) = engine::tool_path("ffmpeg") {
        tokio::process::Command::new(&ff)
            .args(["-v", "error", "-y", "-i"])
            .arg(path)
            .args(["-map", "0:a", "-c:a", "pcm_s16le"])
            .arg(&tmp)
            .status()
            .await
            .map(|s| s.success() && tmp.exists())
            .unwrap_or(false)
    } else {
        // Fallback: system converter.
        #[cfg(target_os = "macos")]
        {
            tokio::process::Command::new("/usr/bin/afconvert")
                .args(["-f", "WAVE", "-d", "LEI16"])
                .arg(path)
                .arg(&tmp)
                .status()
                .await
                .map(|s| s.success() && tmp.exists())
                .unwrap_or(false)
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    };
    if !ok || !tmp.exists() {
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    std::fs::rename(&tmp, &out).ok()?;
    Some(out)
}

fn simple_hash(s: &str) -> u64 {
    let mut h: u64 = 1469598103934665603;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(1099511628211);
    }
    h
}

// ------------------------------------------------------------------ updates

/// "1.2.3" -> (1, 2, 3). Missing parts are 0; a leading v is ignored.
fn parse_version(v: &str) -> (u64, u64, u64) {
    let v = v.trim().trim_start_matches(['v', 'V']);
    let core = v.split(['-', '+']).next().unwrap_or(v);
    let mut it = core.split('.').map(|x| x.parse::<u64>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0), it.next().unwrap_or(0))
}

/// True when `latest` is a newer release than `current`.
fn is_newer(latest: &str, current: &str) -> bool {
    parse_version(latest) > parse_version(current)
}

/// Installer script URL used for self-update.
fn installer_url() -> String {
    format!("https://raw.githubusercontent.com/{REPO}/main/scripts/install-mac.sh")
}

/// Fetches the latest release metadata via the system curl binary; honours the cache TTL.
async fn check_for_update(state: &AppState, max_age: u64) {
    {
        let u = state.update.lock().unwrap();
        if u.checked_at > 0 && now_ts().saturating_sub(u.checked_at) < max_age {
            return;
        }
    }
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let out = tokio::process::Command::new("/usr/bin/curl")
        .args(["-fsSL", "--max-time", "8", "-H", "Accept: application/vnd.github+json", "-H", "User-Agent: bpm", &url])
        .output()
        .await;
    // Start from the cached record so a failed request does not clear it.
    let mut info = state.update.lock().unwrap().clone();
    info.checked_at = now_ts();
    info.error.clear();
    match out {
        Ok(o) if o.status.success() => {
            match serde_json::from_slice::<Value>(&o.stdout) {
                Ok(v) => {
                    info.latest = v.get("tag_name").and_then(|x| x.as_str()).unwrap_or("").trim_start_matches(['v', 'V']).to_string();
                    info.url = v.get("html_url").and_then(|x| x.as_str()).unwrap_or("").to_string();
                    info.notes = v.get("body").and_then(|x| x.as_str()).unwrap_or("").to_string();
                }
                Err(e) => info.error = format!("bad GitHub reply: {e}"),
            }
        }
        Ok(o) => info.error = String::from_utf8_lossy(&o.stderr).trim().to_string(),
        Err(e) => info.error = format!("curl: {e}"),
    }
    *state.update.lock().unwrap() = info;
}

async fn api_update_check(State(st): State<AppState>) -> Json<Value> {
    check_for_update(&st, 0).await;
    let u = st.update.lock().unwrap().clone();
    Json(update_json(&u))
}

fn update_json(u: &UpdateInfo) -> Value {
    let available = !u.latest.is_empty() && is_newer(&u.latest, APP_VERSION);
    json!({
        "current": APP_VERSION,
        "latest": u.latest,
        "update_available": available,
        "url": u.url,
        "notes": u.notes,
        "error": u.error,
        "checked_at": u.checked_at,
    })
}

async fn api_update_status(State(st): State<AppState>) -> Json<Value> {
    // Triggered by a page load.
    check_for_update(&st, UPDATE_PAGE_SECS).await;
    let u = st.update.lock().unwrap().clone();
    Json(update_json(&u))
}

/// Runs the installer script and exits so the new process can bind the port.
/// Only valid for binaries under ~/.local/bin.
async fn api_update_apply(State(st): State<AppState>) -> Json<Value> {
    check_for_update(&st, 0).await;
    let u = st.update.lock().unwrap().clone();
    if u.latest.is_empty() {
        let why = if u.error.is_empty() { "Couldn't reach GitHub".to_string() } else { format!("Couldn't reach GitHub: {}", u.error) };
        return Json(json!({"ok": false, "error": why}));
    }
    if !is_newer(&u.latest, APP_VERSION) {
        return Json(json!({"ok": false, "error": format!("Already up to date (v{APP_VERSION})")}));
    }
    let exe = std::env::current_exe().unwrap_or_default();
    let home = dirs_home();
    let installed = exe.starts_with(home.join(".local/bin"));
    if !installed {
        return Json(json!({
            "ok": false,
            "error": format!("This copy isn't the installed app — update it from its folder (git pull && ./install.sh), or reinstall from https://github.com/{REPO}/releases/latest"),
        }));
    }
    let script = installer_url();
    // Spawn the installer detached; it replaces the binary and restarts the service.
    let cmd = format!(
        "rm -f /tmp/bpm-update.exit; (curl -fsSL '{script}' | zsh -s v{ver}) >/tmp/bpm-update.log 2>&1; echo $? > /tmp/bpm-update.exit",
        script = script,
        ver = u.latest
    );
    match tokio::process::Command::new("/bin/zsh")
        .args(["-c", &cmd])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(_) => {
            // Flush the response, then exit so the installer can replace the binary.
            tokio::spawn(async {
                tokio::time::sleep(std::time::Duration::from_millis(600)).await;
                std::process::exit(0);
            });
            Json(json!({"ok": true, "version": u.latest, "message": format!("Updating to v{}… the app will reopen.", u.latest)}))
        }
        Err(e) => Json(json!({"ok": false, "error": format!("couldn't start the updater: {e}")})),
    }
}

/// Tail of the last self-update log and its exit code.
async fn api_update_log() -> Json<Value> {
    let log = tokio::fs::read_to_string("/tmp/bpm-update.log").await.unwrap_or_default();
    let tail: String = {
        let t = log.trim();
        let lines: Vec<&str> = t.lines().collect();
        lines[lines.len().saturating_sub(6)..].join("\n")
    };
    let exit = tokio::fs::read_to_string("/tmp/bpm-update.exit")
        .await
        .ok()
        .and_then(|t| t.trim().parse::<i32>().ok());
    Json(json!({"log": tail, "exit": exit}))
}

fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/api/status", get(api_status))
        .route("/api/jobs", get(api_jobs))
        .route("/api/download", post(api_download))
        .route("/api/cancel", post(api_cancel))
        .route("/api/resume", post(api_resume))
        .route("/api/login", post(api_login))
        .route("/api/nowplaying", get(api_now_playing))
        .route("/api/library", get(api_library))
        .route("/api/preview", get(api_preview))
        .route("/api/search", get(api_search))
        .route("/api/files", get(api_files))
        .route("/api/audio", get(api_audio))
        .route("/api/cover", get(api_cover))
        .route("/api/reveal", post(api_reveal))
        .route("/api/quit", post(api_quit))
        .route("/api/settings", get(api_settings_get).post(api_settings_set))
        .route("/api/update/status", get(api_update_status))
        .route("/api/update/check", post(api_update_check))
        .route("/api/update/apply", post(api_update_apply))
        .route("/api/update/log", get(api_update_log))
        .route("/api/source-b/status", get(api_source_b_status))
        .route("/api/source-b/setup", post(api_source_b_setup))
        .route("/api/source-b/login/start", post(api_source_b_login_start))
        .route("/api/source-b/login/cred", post(api_source_b_login_cred))
        .route("/api/source-b/login/2fa", post(api_source_b_login_2fa))
        .route("/api/source-b/logout", post(api_source_b_logout))
        .route("/api/source-b/search", get(api_source_b_search))
        .route("/api/source-b/preview", get(api_source_b_preview))
        .route("/api/source-b/library", get(api_source_b_library))
        .route("/api/source-b/nowplaying", get(api_source_b_now_playing))
        .layer(axum::middleware::from_fn(guard))
        .with_state(state)
}

// ------------------------------------------------------------------ entry

#[tokio::main]
async fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn,bpm=info"))
        .init();
    let cli = Cli::parse();
    let out = out_dir(&cli.out);
    let cli_format = engine::OutFormat::from_str(&cli.format);
    let cmd = cli.cmd.unwrap_or(Cmd::Serve { no_open: false });

    match cmd {
        Cmd::Outdir => {
            println!("{}", out.display());
            return;
        }
        Cmd::Version => {
            println!("bpm {APP_VERSION}");
            return;
        }
        Cmd::Login => {
            match connect_session().await {
                Ok(session) => {
                    println!("✓ Signed in as {}", session.username());
                    println!("Credentials cached in {}", config_dir().display());
                }
                Err(e) => {
                    eprintln!("✗ {e}");
                    std::process::exit(1);
                }
            }
            return;
        }
        Cmd::Get { url } => {
            let session = match connect_session().await {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("✗ {e}");
                    std::process::exit(1);
                }
            };
            let uri = match engine::parse_url(&url) {
                Some(u) => u,
                None => {
                    eprintln!("✗ Invalid reference: {url}");
                    std::process::exit(1);
                }
            };
            let (title, items) = match engine::resolve(&session, &uri).await {
                Ok(x) => x,
                Err(e) => {
                    eprintln!("✗ Could not resolve link: {e}");
                    std::process::exit(1);
                }
            };
            println!("{title} — {} item(s)", items.len());
            let mut fail = 0;
            let notify = |m: &str| println!("   ⏳ {m}");
            for (i, it) in items.iter().enumerate() {
                match engine::download_uri_str(&session, &it.uri, &out, cli_format, &notify).await {
                    Ok(msg) => println!("[{}/{}] {msg}", i + 1, items.len()),
                    Err(e) => {
                        fail += 1;
                        eprintln!("[{}/{}] ✗ {} — {}: {}", i + 1, items.len(), it.artist, it.title, e);
                    }
                }
            }
            println!("Saved in {}", out.display());
            if fail > 0 {
                std::process::exit(2);
            }
            return;
        }
        Cmd::Status => {
            println!("out: {}", out.display());
            println!("config: {}", config_dir().display());
            println!("signed in: {}", cached_credentials().is_some());
            let (rem, _, paused) = engine::rate_state();
            if paused {
                println!("rate gate cooldown: {rem}s left");
            }
            return;
        }
        Cmd::Url { url } => {
            // URL-scheme invocation: forward to a running instance, else spawn one.
            let port = cli.port;
            let base = format!("http://127.0.0.1:{port}");
            let link = url.strip_prefix("bpm://").unwrap_or(&url).to_string();
            let fmt = cli.format.clone();
            let client = post_download(&base, &link, &fmt).await;
            if client.is_err() {
                let exe = std::env::current_exe().unwrap_or_default();
                let _ = std::process::Command::new(exe)
                    .arg("serve")
                    .arg("--port")
                    .arg(port.to_string())
                    .arg("--out")
                    .arg(out.display().to_string())
                    .spawn();
                for _ in 0..30 {
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if post_download(&base, &link, &fmt).await.is_ok() {
                        return;
                    }
                }
                eprintln!("Could not reach the bpm app on port {port}");
            }
            return;
        }
        Cmd::SetupSource => {
            let cfg = config_dir();
            let _ = std::fs::create_dir_all(&cfg);
            let script = cfg.join(source_b::BRIDGE_SCRIPT);
            let _ = std::fs::write(&script, WORKER_SRC);
            let source_b = Arc::new(source_b::SourceB::new(cfg, script));
            println!("Installing auxiliary Python runtime…");
            match source_b.setup_blocking().await {
                Ok(()) => println!("✓ Python runtime installed in {}", source_b.venv_dir().display()),
                Err(e) => {
                    eprintln!("✗ {e}");
                    std::process::exit(1);
                }
            }
        }
        Cmd::Serve { no_open } => {
            run_server(cli.port, out, no_open).await;
        }
    }
}

/// Sends a single POST /api/download request over a raw TCP stream.
async fn post_download(base: &str, link: &str, format: &str) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.strip_prefix("http://").unwrap_or(base).to_string();
    let body = serde_json::json!({ "url": link, "format": format }).to_string();
    let mut stream = tokio::net::TcpStream::connect(&addr)
        .await
        .map_err(|e| e.to_string())?;
    let req = format!(
        "POST /api/download HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    let _ = stream.read_to_end(&mut buf).await;
    if buf.starts_with(b"HTTP/1.1 200") || buf.starts_with(b"HTTP/1.0 200") {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&buf[..buf.len().min(80)]).to_string())
    }
}

async fn run_server(port: u16, out: PathBuf, no_open: bool) {
    std::fs::create_dir_all(&out).ok();
    // Reload any persisted rate-gate state before serving requests.
    engine::init_rate_state_from_disk();
    let (tx, rx) = mpsc::unbounded_channel();
    let (source_b_tx, source_b_rx) = mpsc::unbounded_channel();
    let session = Arc::new(tokio::sync::OnceCell::new());

    // Session bootstrap after startup:
    //   1) cached credentials connect      -> authenticated
    //   2) cached credentials fail         -> start the auth flow
    //   3) no cached credentials           -> start the auth flow immediately
    let login_state = Arc::new(Mutex::new(None));
    {
        let cell = session.clone();
        let ls = login_state.clone();
        let had_creds = cached_credentials().is_some();
        tokio::spawn(async move {
            if had_creds {
                match connect_session().await {
                    Ok(s) => {
                        log::info!("connected as {}", s.username());
                        let _ = cell.set(s);
                        return;
                    }
                    Err(e) => log::warn!("cached sign-in failed: {e}; prompting for a fresh sign-in"),
                }
            }
            // Short delay so the UI can render before the auth flow begins.
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            if cell.get().is_some() { return; }
            *ls.lock().unwrap() = Some("pending".into());
            match connect_session().await {
                Ok(s) => {
                    log::info!("signed in as {}", s.username());
                    let _ = cell.set(s);
                    *ls.lock().unwrap() = Some("done".into());
                }
                Err(e) => {
                    log::warn!("sign-in failed: {e}");
                    *ls.lock().unwrap() = Some(format!("error: {e}"));
                }
            }
        });
    }

    // Source B: materialise the IPC worker script and initialise the Python runtime.
    let cfg = config_dir();
    let _ = std::fs::create_dir_all(&cfg);
    let bridge_script = cfg.join(source_b::BRIDGE_SCRIPT);
    // Rewrite the worker script from the embedded copy on every start.
    let _ = std::fs::write(&bridge_script, WORKER_SRC);
    let source_b = Arc::new(source_b::SourceB::new(cfg, bridge_script));
    source_b.start_setup();

    let state = AppState {
        session,
        jobs: Arc::new(Mutex::new(Vec::new())),
        out: out.clone(),
        settings: Arc::new(Mutex::new(Settings::load())),
        tx,
        source_b_tx,
        login_state,
        source_b: source_b.clone(),
        source_b_login: Arc::new(Mutex::new(None)),
        update: Arc::new(Mutex::new(UpdateInfo::default())),
    };
    spawn_source_b_event_pump(state.clone());
    // Push persisted source B options to the worker at startup.
    {
        let st_cfg = state.clone();
        tokio::spawn(async move {
            let keep = st_cfg.settings.lock().unwrap().keep_original_source_b;
            if st_cfg.source_b.python().exists() {
                let _ = st_cfg.source_b.send("config", json!({"keep_original": keep})).await;
            }
        });
    }
    load_jobs(&state);
    {
        let st_u = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(4)).await;
            // Short wall-clock ticks so sleep/resume does not delay the next check.
            loop {
                check_for_update(&st_u, UPDATE_EVERY_SECS).await;
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;
            }
        });
    }
    tokio::spawn(worker(state.clone(), rx));
    tokio::spawn(source_b_worker(state.clone(), source_b_rx));

    let effective_out = state.out_dir();
    let app = build_router(state);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("✗ Could not listen on 127.0.0.1:{port}: {e}");
            std::process::exit(1);
        }
    };
    let url = format!("http://127.0.0.1:{port}/");
    println!("bpm — open {url}");
    println!("saving to {}", effective_out.display());
    if !no_open {
        let _ = std::process::Command::new("open").arg(&url).spawn();
    }
    if let Err(e) = axum::serve(listener, app).await {
        eprintln!("server error: {e}");
    }
}

#[cfg(test)]
mod update_tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert_eq!(parse_version("v1.2.3"), (1, 2, 3));
        assert_eq!(parse_version("1.10.0-beta"), (1, 10, 0));
        assert!(is_newer("1.2.0", "1.1.9"));
        assert!(is_newer("v1.1.0", "1.0.0"));
        assert!(is_newer("2.0", "1.9.9"));
        assert!(!is_newer("1.1.0", "1.1.0"));
        assert!(!is_newer("1.0.0", "1.1.0"));
        assert!(!is_newer("", "1.1.0"));
    }
}
