//! How the last session ended, and whether the window stops answering: what the anonymous
//! statistics report about failures (lib/analytics.ts, never content). Murmur crashing in C++
//! (onnxruntime, llama.cpp), a hang the user ends by force-quitting, or the system killing it all
//! look the same from inside: the session doesn't end cleanly. So a small file says the session
//! is running (and whether it's recording, whether the window hangs, where Rust panicked), it's
//! removed on a clean quit, and finding it at the next start means the last one ended badly.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

/// The window counts as hung after this long without the main thread answering.
const HANG_AFTER: Duration = Duration::from_secs(10);

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Session {
    recording: bool,
    hung: bool,
    /// Where Rust panicked ("crate/src/file.rs:123"), never the message (it may carry paths or text).
    panic: Option<String>,
}

/// The last session, when it didn't end cleanly: for `previous_session` (the interface reports it).
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Previous {
    pub recording: bool,
    pub hung: bool,
    pub panic: Option<String>,
}

static FILE: OnceLock<PathBuf> = OnceLock::new();
static NOW: Mutex<Session> = Mutex::new(Session { recording: false, hung: false, panic: None });
static PREVIOUS: Mutex<Option<Previous>> = Mutex::new(None);

fn write(session: &Session) {
    if let Some(path) = FILE.get() {
        let _ = std::fs::write(path, serde_json::to_vec(session).unwrap_or_default());
    }
}

fn update(change: impl FnOnce(&mut Session)) {
    let mut now = NOW.lock().unwrap_or_else(|e| e.into_inner());
    change(&mut now);
    write(&now);
}

/// At startup: reads how the last session ended, starts this one, the panic hook and the watchdog.
pub fn init(app: &AppHandle) {
    let Ok(dir) = app.path().app_data_dir() else { return };
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("session.json");
    if let Ok(bytes) = std::fs::read(&path) {
        let last: Session = serde_json::from_slice(&bytes).unwrap_or_default();
        log::warn!(
            "the last session didn't end cleanly (recording={} hung={} panic={})",
            last.recording,
            last.hung,
            last.panic.as_deref().unwrap_or("no")
        );
        *PREVIOUS.lock().unwrap() = Some(Previous { recording: last.recording, hung: last.hung, panic: last.panic });
    }
    let _ = FILE.set(path);
    write(&Session::default());

    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let at = info.location().map(|l| format!("{}:{}", short_path(l.file()), l.line()));
        log::error!("panic at {}", at.as_deref().unwrap_or("?"));
        update(|s| s.panic = at);
        previous(info);
    }));

    watch(app.clone());
}

/// "/Users/someone/.cargo/registry/src/…/tauri-2.12.4/src/app.rs" → "tauri-2.12.4/src/app.rs":
/// the crate and the file, without the folder of whoever built it.
fn short_path(file: &str) -> String {
    let parts: Vec<&str> = file.split(['/', '\\']).collect();
    match parts.iter().rposition(|p| *p == "src") {
        Some(i) => parts[i.saturating_sub(1)..].join("/"),
        _ => parts.last().unwrap_or(&"?").to_string(),
    }
}

/// A recording started or stopped (shell::set_recording).
pub fn set_recording(on: bool) {
    update(|s| s.recording = on);
}

/// Quitting normally: the session ended well.
pub fn clean_exit() {
    if let Some(path) = FILE.get() {
        let _ = std::fs::remove_file(path);
    }
}

/// The last session, if it ended badly; once (the interface asks at startup).
pub fn previous() -> Option<Previous> {
    PREVIOUS.lock().unwrap().take()
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Every second, asks the main thread to answer; when it hasn't for `HANG_AFTER`, the window is
/// hung (written down, in case it never comes back), and when it answers again, the interface
/// is told for how long ("app-hung").
fn watch(app: AppHandle) {
    static ANSWERED: AtomicU64 = AtomicU64::new(0);
    static ASKED: AtomicBool = AtomicBool::new(false);
    ANSWERED.store(now_ms(), Ordering::SeqCst);
    std::thread::Builder::new()
        .name("murmur-watchdog".into())
        .spawn(move || {
            let mut hung_since: Option<u64> = None;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                // One question at a time: they'd pile up while it's stuck.
                if !ASKED.swap(true, Ordering::SeqCst) {
                    let _ = app.run_on_main_thread(|| {
                        ANSWERED.store(now_ms(), Ordering::SeqCst);
                        ASKED.store(false, Ordering::SeqCst);
                    });
                }
                let silent = now_ms().saturating_sub(ANSWERED.load(Ordering::SeqCst));
                match hung_since {
                    None if silent > HANG_AFTER.as_millis() as u64 => {
                        hung_since = Some(ANSWERED.load(Ordering::SeqCst));
                        log::warn!("the window hasn't answered for {} s", silent / 1000);
                        update(|s| s.hung = true);
                    }
                    Some(since) if silent < 2_000 => {
                        let seconds = ANSWERED.load(Ordering::SeqCst).saturating_sub(since) / 1000;
                        log::warn!("the window answers again after {seconds} s");
                        update(|s| s.hung = false);
                        let _ = app.emit("app-hung", seconds);
                        hung_since = None;
                    }
                    _ => {}
                }
            }
        })
        .ok();
}

#[cfg(test)]
mod tests {
    use super::short_path;

    #[test]
    fn panic_places_leave_out_whose_computer_built_it() {
        assert_eq!(short_path("/Users/quico/.cargo/registry/src/index.crates.io-1/tauri-2.12.4/src/app.rs"), "tauri-2.12.4/src/app.rs");
        assert_eq!(short_path("src/lib.rs"), "src/lib.rs");
        assert_eq!(short_path("/home/someone/murmur/app/src-tauri/src/shell.rs"), "src-tauri/src/shell.rs");
        assert_eq!(short_path("C:\\Users\\x\\core\\src\\engine.rs"), "core/src/engine.rs");
    }
}
