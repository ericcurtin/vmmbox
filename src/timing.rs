//! `VMMBOX_TIMING=1`: one stderr line per phase of a command, with the
//! milliseconds since the command started. Off by default; when off, a mark
//! is one atomic load.

use std::sync::OnceLock;
use std::time::Instant;

static START: OnceLock<Option<Instant>> = OnceLock::new();

/// Whether the value of `VMMBOX_TIMING` turns the lines on.
fn is_on(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| !v.is_empty() && v != "0")
}

/// Read `VMMBOX_TIMING` and start the clock. Call first thing in `main`.
pub fn init() {
    let on = is_on(std::env::var_os("VMMBOX_TIMING").as_deref());
    let _ = START.set(on.then(Instant::now));
}

pub fn enabled() -> bool {
    matches!(START.get(), Some(Some(_)))
}

/// `vmmbox timing:     12.3 ms  phase`
fn line(ms: f64, phase: &str) -> String {
    format!("vmmbox timing: {ms:8.1} ms  {phase}")
}

/// Print `phase` and the milliseconds since `init`.
pub fn mark(phase: &str) {
    if let Some(Some(start)) = START.get() {
        crate::http::note(&line(start.elapsed().as_secs_f64() * 1000.0, phase));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn only_a_non_empty_value_other_than_zero_turns_it_on() {
        assert!(!is_on(None));
        assert!(!is_on(Some(OsStr::new(""))));
        assert!(!is_on(Some(OsStr::new("0"))));
        assert!(is_on(Some(OsStr::new("1"))));
        assert!(is_on(Some(OsStr::new("yes"))));
    }

    #[test]
    fn a_line_is_the_milliseconds_then_the_phase() {
        assert_eq!(
            line(12.34, "spawn qemu"),
            "vmmbox timing:     12.3 ms  spawn qemu"
        );
        assert_eq!(
            line(2345.67, "ssh port open"),
            "vmmbox timing:   2345.7 ms  ssh port open"
        );
    }

    #[test]
    fn marks_cost_nothing_and_print_nothing_when_the_clock_never_started() {
        // `init` is never called by the tests, so the timer is off.
        assert!(!enabled());
        mark("ignored");
    }
}
