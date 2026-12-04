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
