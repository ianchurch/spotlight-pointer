//! Lightweight rotating diagnostic log (`spotlight-pointer.log`) in the user config dir.
//!
//! Logs lifecycle events (startup, displays, sleep/wake, HID++ connect/disconnect/re-divert,
//! summarized pointer holds) without spamming per-frame gyro packets, so mid-presentation
//! issues can always be diagnosed cleanly.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_LOG_BYTES: u64 = 512 * 1024;
static LOG_LOCK: Mutex<()> = Mutex::new(());

pub fn log_path() -> PathBuf {
    crate::config::AppConfig::config_path()
        .and_then(|p| p.parent().map(|d| d.join("spotlight-pointer.log")))
        .unwrap_or_else(|| PathBuf::from("spotlight-pointer.log"))
}

fn timestamp_now() -> String {
    #[cfg(windows)]
    {
        use winapi::um::minwinbase::SYSTEMTIME;
        use winapi::um::sysinfoapi::GetLocalTime;
        let mut st: SYSTEMTIME = unsafe { std::mem::zeroed() };
        unsafe { GetLocalTime(&mut st) };
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
        )
    }
    #[cfg(not(windows))]
    {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        format!("unix:{}", secs)
    }
}

pub fn log(msg: &str) {
    let _guard = match LOG_LOCK.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() >= MAX_LOG_BYTES {
            let old = path.with_extension("log.old");
            let _ = fs::remove_file(&old);
            let _ = fs::rename(&path, &old);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[{}] {}", timestamp_now(), msg);
    }
}

/// Open the diagnostic log in the user's default editor (Notepad on Windows, xdg-open on Linux).
pub fn open_log_file() {
    let path = log_path();
    if !path.exists() {
        log("Diagnostic log opened");
    }
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("notepad.exe").arg(&path).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
    }
}
