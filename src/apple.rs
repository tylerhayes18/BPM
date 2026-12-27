//! Apple Music support.
//!
//! The heavy lifting (Apple Account sign-in, catalog + library access, lossless
//! ALAC / AAC decryption) lives in the `gamdl` Python library, driven through
//! `scripts/am_bridge.py`. This module owns that bridge process: one long-lived
//! child that speaks newline-delimited JSON on stdin/stdout, because only one
//! process may hold an Apple Account device at a time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{broadcast, oneshot};

pub const VENV_DIR: &str = "am/venv";
pub const BRIDGE_SCRIPT: &str = "am_bridge.py";

/// Where the bridge process is in its lifecycle.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BridgeInfo {
    /// The Python environment with gamdl is present.
    pub venv_ready: bool,
    /// The bridge process is currently running.
    pub running: bool,
    /// Installing gamdl right now (setup progress).
    pub setting_up: bool,
    pub setup_note: String,
}

struct Inner {
    child: Option<Child>,
    pending: HashMap<u64, oneshot::Sender<Value>>,
    events: broadcast::Sender<Value>,
    next_id: u64,
}

pub struct Apple {
    config_dir: PathBuf,
    script: PathBuf,
    inner: Mutex<Inner>,
    /// The child's stdin, held separately so writes can await without holding
    /// the std mutex across an await point.
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    setup: Mutex<SetupState>,
    starting: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct SetupState {
    running: bool,
    note: String,
}

impl Apple {
    pub fn new(config_dir: PathBuf, script: PathBuf) -> Self {
        let (events, _) = broadcast::channel(256);
        Apple {
            config_dir,
            script,
            inner: Mutex::new(Inner {
                child: None,
                pending: HashMap::new(),
                events,
                next_id: 1000,
            }),
            stdin: tokio::sync::Mutex::new(None),
            setup: Mutex::new(SetupState::default()),
            starting: tokio::sync::Mutex::new(()),
        }
    }

    pub fn venv_dir(&self) -> PathBuf {
        self.config_dir.join(VENV_DIR)
    }

    pub fn python(&self) -> PathBuf {
        self.venv_dir().join("bin").join("python")
    }

    pub fn auth_path(&self) -> PathBuf {
        self.config_dir.join("apple-auth.json")
    }

    pub fn info(&self) -> BridgeInfo {
        let running = self.stdin.try_lock().map(|g| g.is_some()).unwrap_or(false);
        let s = self.setup.lock().unwrap();
        BridgeInfo {
            venv_ready: self.python().exists(),
            running,
            setting_up: s.running,
            setup_note: s.note.clone(),
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Value> {
        self.inner.lock().unwrap().events.subscribe()
    }

    /// Start `gamdl` installation in the background (venv + pip install).
    /// Safe to call repeatedly; a no-op if a setup is already running or done.
    pub fn start_setup(self: &Arc<Self>) {
        {
            let mut s = self.setup.lock().unwrap();
            if s.running || self.python().exists() {
                return;
            }
            s.running = true;
            s.note = "Preparing Apple Music support…".into();
        }
        let this = self.clone();
        tokio::spawn(async move {
            let res = this.run_setup().await;
            let mut s = this.setup.lock().unwrap();
            s.running = false;
            match res {
                Ok(()) => s.note = "Apple Music support ready".into(),
                Err(e) => {
                    s.note = format!("setup failed: {e}");
                    log::warn!("apple setup: {e}");
                }
            }
        });
    }

    /// Run the setup and wait for it (CLI path).
    pub async fn setup_blocking(self: &Arc<Self>) -> Result<(), String> {
        self.run_setup().await
    }

    async fn run_setup(&self) -> Result<(), String> {
        // Already installed (fresh install or an update): don't rebuild the
        // 70 MB Python environment again.
        if self.python().exists() {
            return Ok(());
        }
        let venv = self.venv_dir();
        if let Some(parent) = venv.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|e| e.to_string())?;
        }
        // Prefer `uv` (fast, already common on dev Macs); fall back to the
        // system python's venv + pip.
        if let Some(uv) = which("uv") {
            let uv_s = uv.to_string_lossy().to_string();
            self.set_note("Creating the Python environment…");
            run_cmd(&uv_s, &["venv", "--python", "3.13", venv.to_string_lossy().as_ref()]).await?;
            self.set_note("Installing Apple Music components (about 70 MB)…");
            run_cmd(
                &uv_s,
                &[
                    "pip",
                    "install",
                    "--python",
                    self.python().to_string_lossy().as_ref(),
                    "gamdl[widevine]",
                ],
            )
            .await?;
        } else {
            let py = which("python3").ok_or("python3 not found")?;
            let py_s = py.to_string_lossy().to_string();
            self.set_note("Creating the Python environment…");
            run_cmd(&py_s, &["-m", "venv", venv.to_string_lossy().as_ref()]).await?;
            self.set_note("Installing Apple Music components (about 70 MB)…");
            run_cmd(
                &self.python().to_string_lossy(),
                &["-m", "pip", "install", "gamdl[widevine]"],
            )
            .await?;
        }
        if !self.python().exists() {
            return Err("python environment was not created".into());
        }
        Ok(())
    }

    fn set_note(&self, note: &str) {
        if let Ok(mut s) = self.setup.lock() {
            s.note = note.to_string();
        }
    }

    /// Make sure the bridge process is running.
    pub async fn ensure_running(self: &Arc<Self>) -> Result<(), String> {
        let _guard = self.starting.lock().await;
        {
            let alive = {
                let mut inner = self.inner.lock().unwrap();
                if let Some(child) = inner.child.as_mut() {
                    if let Ok(Some(_)) = child.try_wait() {
                        inner.child = None;
                        false
                    } else {
                        true
                    }
                } else {
                    false
                }
            };
            if alive {
                if self.stdin.lock().await.is_some() {
                    return Ok(());
                }
            }
        }
        if !self.python().exists() {
            return Err("Apple Music support is not installed yet".into());
        }
        if !self.script.exists() {
            return Err(format!("bridge script missing at {}", self.script.display()));
        }
        let mut cmd = Command::new(self.python());
        cmd.arg(&self.script)
            .env("SPOTISNATCH_AM_AUTH", self.auth_path())
            .env("PYTHONUNBUFFERED", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| format!("start Apple bridge: {e}"))?;
        let stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let stderr = child.stderr.take();
        *self.stdin.lock().await = Some(stdin);
        {
            let mut inner = self.inner.lock().unwrap();
            inner.child = Some(child);
        }
        // Reader task: route responses to waiters, broadcast events.
        let this = self.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                this.dispatch(&v);
            }
            // Bridge exited.
            *this.stdin.lock().await = None;
            let mut inner = this.inner.lock().unwrap();
            inner.child = None;
            inner.pending.clear();
            let _ = inner.events.send(json!({"event": "bridge_exited"}));
        });
        if let Some(err) = stderr {
            let mut lines = BufReader::new(err).lines();
            tokio::spawn(async move {
                while let Ok(Some(line)) = lines.next_line().await {
                    log::debug!("am_bridge: {line}");
                }
            });
        }
        Ok(())
    }

    fn dispatch(&self, v: &Value) {
        let mut inner = self.inner.lock().unwrap();
        // Events (no id): re-broadcast.
        if v.get("event").is_some() && v.get("id").is_none() {
            let _ = inner.events.send(v.clone());
            return;
        }
        if let Some(id) = v.get("id").and_then(|x| x.as_u64()) {
            if let Some(tx) = inner.pending.remove(&id) {
                let _ = tx.send(v.clone());
                return;
            }
        }
        let _ = inner.events.send(v.clone());
    }

    /// Send one command and await its response.
    pub async fn call(self: &Arc<Self>, cmd: &str, args: Value) -> Result<Value, String> {
        self.ensure_running().await?;
        let (id, rx) = {
            let mut inner = self.inner.lock().unwrap();
            let id = inner.next_id;
            inner.next_id += 1;
            let (tx, rx) = oneshot::channel();
            inner.pending.insert(id, tx);
            (id, rx)
        };
        let mut msg = serde_json::Map::new();
        msg.insert("id".into(), json!(id));
        msg.insert("cmd".into(), json!(cmd));
        if let Value::Object(o) = args {
            for (k, v) in o {
                msg.insert(k, v);
            }
        }
        let line = serde_json::to_string(&Value::Object(msg)).unwrap_or_default();
        {
            let mut guard = self.stdin.lock().await;
            let stdin = guard.as_mut().ok_or("bridge is not running")?;
            stdin
                .write_all(format!("{line}\n").as_bytes())
                .await
                .map_err(|e| format!("bridge write: {e}"))?;
            stdin.flush().await.map_err(|e| format!("bridge write: {e}"))?;
        }
        match tokio::time::timeout(std::time::Duration::from_secs(120), rx).await {
            Ok(Ok(v)) => {
                let ok = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                if ok {
                    Ok(v.get("data").cloned().unwrap_or(Value::Null))
                } else {
                    Err(v
                        .get("error")
                        .and_then(|x| x.as_str())
                        .unwrap_or("Apple Music request failed")
                        .to_string())
                }
            }
            Ok(Err(_)) => Err("Apple bridge closed".into()),
            Err(_) => Err("Apple Music request timed out".into()),
        }
    }

    /// Send a command without waiting for a response (for fire-and-forget
    /// commands like cancel).
    pub async fn send(self: &Arc<Self>, cmd: &str, args: Value) -> Result<(), String> {
        self.ensure_running().await?;
        let mut msg = serde_json::Map::new();
        msg.insert("cmd".into(), json!(cmd));
        if let Value::Object(o) = args {
            for (k, v) in o {
                msg.insert(k, v);
            }
        }
        let line = serde_json::to_string(&Value::Object(msg)).unwrap_or_default();
        let mut guard = self.stdin.lock().await;
        let stdin = guard.as_mut().ok_or("bridge is not running")?;
        stdin
            .write_all(format!("{line}\n").as_bytes())
            .await
            .map_err(|e| format!("bridge write: {e}"))?;
        stdin.flush().await.map_err(|e| format!("bridge write: {e}"))?;
        Ok(())
    }
}

fn which(prog: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    // Launched from the desktop app the PATH is minimal, so include the usual
    // Homebrew / user bin locations explicitly.
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    dirs.extend([
        home.join(".local/bin"),
        home.join(".cargo/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
    ]);
    for dir in dirs {
        let p = dir.join(prog);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

async fn run_cmd(prog: &str, args: &[&str]) -> Result<(), String> {
    let out = Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("{prog}: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "{} {}: {}",
            prog,
            args.first().copied().unwrap_or(""),
            err.lines().last().unwrap_or("failed")
        ));
    }
    Ok(())
}

static UNUSED: AtomicU64 = AtomicU64::new(0);
#[allow(dead_code)]
fn _keep(_: &AtomicU64) {
    let _ = UNUSED.load(Ordering::Relaxed);
}
