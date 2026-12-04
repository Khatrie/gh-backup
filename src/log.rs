//! Progress lines from backups, checks and restores. Printed to the terminal
//! (stdout / stderr) and, when the desktop app has set a sink, also shown in
//! its Activity panel.

use std::sync::Mutex;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
}

type Sink = Box<dyn Fn(Level, &str) + Send + Sync>;
static SINK: Mutex<Option<Sink>> = Mutex::new(None);

/// Sends every later progress line to `f` as well.
pub fn set_sink(f: impl Fn(Level, &str) + Send + Sync + 'static) {
    *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

pub fn line(level: Level, msg: &str) {
    match level {
        Level::Info => println!("{msg}"),
        Level::Warn => eprintln!("{msg}"),
    }
    if let Some(f) = SINK.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        f(level, msg.trim());
    }
}

/// Like `println!`, also shown in the desktop app.
#[macro_export]
macro_rules! say {
    ($($t:tt)*) => { $crate::log::line($crate::log::Level::Info, &format!($($t)*)) };
}

/// Like `eprintln!`, also shown in the desktop app.
#[macro_export]
macro_rules! warn_line {
    ($($t:tt)*) => { $crate::log::line($crate::log::Level::Warn, &format!($($t)*)) };
}

/// How far one repo's backup has got, for a progress bar.
#[derive(Clone, Debug, PartialEq)]
pub struct Progress {
    /// `RepoRef::key()` of the repo.
    pub key: String,
    /// 1-based step out of `steps`.
    pub step: u8,
    pub steps: u8,
    /// e.g. "Downloading history".
    pub phase: String,
    /// 0.0 to 1.0 within the step; None if unknown (spinner).
    pub fraction: Option<f32>,
    /// e.g. "1,234 / 3,253" or "45.2 MB / 120.0 MB, 3.1 MB/s".
    pub detail: String,
}

type ProgressSink = Box<dyn Fn(Option<&Progress>, &str) + Send + Sync>;
static PROGRESS_SINK: Mutex<Option<ProgressSink>> = Mutex::new(None);
static LAST_SENT: Mutex<Option<std::collections::HashMap<String, std::time::Instant>>> =
    Mutex::new(None);

/// Receives progress updates (`Some`) and "this repo is finished" (`None`, key).
pub fn set_progress_sink(f: impl Fn(Option<&Progress>, &str) + Send + Sync + 'static) {
    *PROGRESS_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(f));
}

/// Reports progress. Updates within the same step are sent at most ten
/// times a second, except the first and the last (fraction 1.0).
pub fn progress(p: Progress) {
    let sink = PROGRESS_SINK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(f) = sink.as_ref() else { return };
    let throttle_key = format!("{}\u{0}{}", p.key, p.step);
    {
        let mut last = LAST_SENT.lock().unwrap_or_else(|e| e.into_inner());
        let map = last.get_or_insert_with(Default::default);
        let now = std::time::Instant::now();
        let finished = p.fraction.is_some_and(|x| x >= 1.0);
        if let Some(t) = map.get(&throttle_key)
            && now.duration_since(*t) < std::time::Duration::from_millis(100)
            && !finished
        {
            return;
        }
        map.insert(throttle_key, now);
    }
    f(Some(&p), &p.key);
}

/// The repo's backup ended (done or failed): clear its progress bar.
pub fn progress_clear(key: &str) {
    if let Some(f) = PROGRESS_SINK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
    {
        f(None, key);
    }
    if let Some(map) = LAST_SENT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        map.retain(|k, _| !k.starts_with(&format!("{key}\u{0}")));
    }
}

/// "1.5 MB"
pub fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = n as f64;
    let mut u = 0;
    while v >= 1000.0 && u < UNITS.len() - 1 {
        v /= 1000.0;
        u += 1;
    }
    if u == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Reads one line of `git clone --progress` output, e.g.
/// `Receiving objects:  45% (123/456), 1.20 MiB | 300.00 KiB/s`.
/// Returns (phase, fraction, detail).
pub fn parse_git_progress(line: &str) -> Option<(String, f32, String)> {
    let line = line.trim().trim_start_matches("remote:").trim();
    let (phase, rest) = line.split_once(':')?;
    let rest = rest.trim();
    let pct: f32 = rest.split('%').next()?.trim().parse().ok()?;
    let phase = match phase.trim() {
        "Receiving objects" => "Downloading history",
        "Resolving deltas" => "Unpacking history",
        "Counting objects" | "Enumerating objects" => "Server is preparing the history",
        "Compressing objects" => "Server is compressing the history",
        "Writing objects" => "Packing history",
        _ => return None,
    };
    // "(123/456), 1.20 MiB | 300.00 KiB/s" -> "1.20 MiB, 300.00 KiB/s"
    let detail = rest
        .split_once("), ")
        .map(|(_, d)| d.replace(" | ", ", "))
        .unwrap_or_default();
    let detail = detail
        .trim_end_matches(", done.")
        .trim_end_matches(", done")
        .to_string();
    Some((phase.into(), (pct / 100.0).clamp(0.0, 1.0), detail))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_git_progress() {
        let (p, f, d) =
            parse_git_progress("Receiving objects:  45% (123/456), 1.20 MiB | 300.00 KiB/s")
                .unwrap();
        assert_eq!(p, "Downloading history");
        assert!((f - 0.45).abs() < 1e-6);
        assert_eq!(d, "1.20 MiB, 300.00 KiB/s");
        let (p, f, _) = parse_git_progress("remote: Counting objects: 100% (9/9), done.").unwrap();
        assert_eq!((p.as_str(), f), ("Server is preparing the history", 1.0));
        assert!(parse_git_progress("Cloning into bare repository 'x'...").is_none());
        assert_eq!(human_bytes(999), "999 B");
        assert_eq!(human_bytes(1_500_000), "1.5 MB");
    }
}
