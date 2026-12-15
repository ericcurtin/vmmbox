//! `VMMBOX_TIMING=1`: one stderr line per phase of a command, with the
//! milliseconds since the command started. Off by default; when off, a mark
//! is one atomic load.

use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Option<Instant>> = OnceLock::new();

/// Read `VMMBOX_TIMING` and start the clock. Call first thing in `main`.
pub fn init() {
    let on = std::env::var_os("VMMBOX_TIMING").is_some_and(|v| !v.is_empty() && v != "0");
    let _ = START.set(on.then(Instant::now));
}

pub fn enabled() -> bool {
    matches!(START.get(), Some(Some(_)))
}

/// Print `phase` and the milliseconds since `init`.
pub fn mark(phase: &str) {
    if let Some(Some(start)) = START.get() {
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        eprintln!("vmmbox timing: {ms:8.1} ms  {phase}");
    }
}
