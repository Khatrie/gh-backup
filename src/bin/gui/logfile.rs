//! `gh-backup-gui.log` next to the program (or in the temp folder if that
//! folder can't be written): every Activity line, plus any crash with its
//! backtrace, so a problem leaves a trace even after the window is gone.
//! Over 5 MB it is renamed to `gh-backup-gui.log.1` and a new one started.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

const MAX_BYTES: u64 = 5_000_000;

static FILE: Mutex<Option<(PathBuf, std::fs::File)>> = Mutex::new(None);

/// Opens the log file and installs the crash hook. Returns the file's path.
pub fn init() -> Option<PathBuf> {
    let candidates = [
        gh_backup::config::exe_dir().join("gh-backup-gui.log"),
        std::env::temp_dir().join("gh-backup-gui.log"),
    ];
    for path in candidates {
        if let Some(f) = open(&path) {
            *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some((path.clone(), f));
            install_panic_hook();
            write(&format!(
                "==== gh-backup-gui {} started ({} {}) ====",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ));
            return Some(path);
        }
    }
    install_panic_hook();
    None
}

fn open(path: &std::path::Path) -> Option<std::fs::File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(path, path.with_extension("log.1"));
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

/// Where the log file is, if it could be opened.
pub fn path() -> Option<PathBuf> {
    FILE.lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(p, _)| p.clone())
}

/// Appends one line with a timestamp. Never fails (logging must not crash the app).
pub fn write(line: &str) {
    let mut guard = FILE.lock().unwrap_or_else(|e| e.into_inner());
    let Some((path, f)) = guard.as_mut() else {
        return;
    };
    let stamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S");
    for (i, l) in line.lines().enumerate() {
        let _ = if i == 0 {
            writeln!(f, "{stamp}  {l}")
        } else {
            writeln!(f, "                     {l}")
        };
    }
    let _ = f.flush();
    if f.metadata().is_ok_and(|m| m.len() > MAX_BYTES)
        && let Some(new) = open(path)
    {
        *f = new;
    }
}

fn install_panic_hook() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(no message)".into());
        let at = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let bt = std::backtrace::Backtrace::force_capture();
        write(&format!(
            "CRASH in thread '{thread}' at {at}: {msg}\nBacktrace:\n{bt}"
        ));
        default(info);
    }));
}
