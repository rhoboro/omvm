//! Waiting for a condition by polling it.
use crate::{Result, err};
use std::thread;
use std::time::{Duration, Instant};

/// How often omvm checks what it waits for, such as a guest or a process.
const INTERVAL: Duration = Duration::from_millis(10);

/// Polls until `ready`, failing with `timed_out` after `timeout`.
pub fn until(
    timeout: Duration,
    timed_out: &str,
    ready: impl FnMut() -> Result<bool>,
) -> Result<()> {
    every(timeout, INTERVAL, timed_out, ready)
}

/// `until` with `interval` between polls.
pub fn every(
    timeout: Duration,
    interval: Duration,
    timed_out: &str,
    mut ready: impl FnMut() -> Result<bool>,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if ready()? {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(err(timed_out));
        }
        thread::sleep(interval.min(remaining));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polling_ends_at_a_result_an_error_or_the_deadline() {
        const LONG: Duration = Duration::from_secs(60);
        let mut calls = 0;
        until(LONG, "late", || {
            calls += 1;
            Ok(calls == 3)
        })
        .unwrap();
        assert_eq!(calls, 3);
        assert!(until(LONG, "late", || Err(err("x"))).is_err());
        let late = until(Duration::ZERO, "late", || Ok(false)).unwrap_err();
        assert_eq!(late.to_string(), "late");
    }
}
