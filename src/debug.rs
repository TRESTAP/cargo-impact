//! Debug data (`--debug`, `--debug-file PATH`): where the time of a command
//! goes, and what each changed file selected.
//!
//! Phases are measured always (a clock read each); they are shown, and the
//! per-step build is separated from the test run, only when asked.

use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

static ON: AtomicBool = AtomicBool::new(false);
static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);
/// Name, seconds in all, calls; in the order first seen.
static PHASES: Mutex<Vec<(String, f64, u32)>> = Mutex::new(Vec::new());

/// Turns debug data on; with `file`, each command also appends one JSON
/// line to it.
pub fn enable(file: Option<PathBuf>) {
    ON.store(true, Ordering::Relaxed);
    if file.is_some() {
        *FILE.lock().unwrap() = file;
    }
}

pub fn on() -> bool {
    ON.load(Ordering::Relaxed)
}

/// Runs `f`, adding its time to the phase `name`.
pub fn timed<T>(name: &str, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    add(name, start.elapsed().as_secs_f64());
    out
}

pub fn add(name: &str, secs: f64) {
    let mut phases = PHASES.lock().unwrap();
    match phases.iter_mut().find(|p| p.0 == name) {
        Some(p) => {
            p.1 += secs;
            p.2 += 1;
        }
        None => phases.push((name.to_owned(), secs, 1)),
    }
}

pub fn phases() -> Vec<(String, f64, u32)> {
    PHASES.lock().unwrap().clone()
}

pub fn phases_json() -> serde_json::Value {
    phases()
        .into_iter()
        .map(|(name, secs, calls)| serde_json::json!({"phase": name, "secs": round(secs), "calls": calls}))
        .collect()
}

/// Milliseconds are enough, and keep the JSON readable.
pub fn round(secs: f64) -> f64 {
    (secs * 1000.0).round() / 1000.0
}

/// Appends `record` as one line to the debug file, when one was named. A
/// file that cannot be written is said once and costs nothing else.
pub fn write(record: &serde_json::Value) {
    let Some(path) = FILE.lock().unwrap().clone() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let done = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut f| writeln!(f, "{record}"));
    if let Err(e) = done {
        eprintln!("impact: debug file {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_phase_sums_its_calls() {
        add("test phase", 0.25);
        assert_eq!(timed("test phase", || 7), 7);
        let p = phases().into_iter().find(|p| p.0 == "test phase").unwrap();
        assert_eq!(p.2, 2);
        assert!(p.1 >= 0.25);
        assert_eq!(round(1.23456), 1.235);
    }
}
