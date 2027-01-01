//! Runs one operation on many items with a bounded number of threads.
use crate::{Result, err};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Runs `run` on each of `items`, up to `limit` at a time, and returns the results in
/// the order of `items`. A limit of zero runs sequentially.
pub fn map<T: Sync, R: Send>(items: &[T], limit: usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = items.len().min(limit);
    if workers <= 1 {
        return items.iter().map(run).collect();
    }
    let next = AtomicUsize::new(0);
    let worker = || {
        let mut results = Vec::new();
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(i) else {
                return results;
            };
            results.push((i, run(item)));
        }
    };
    let mut results = thread::scope(|scope| {
        let threads = start_workers(workers - 1, || {
            thread::Builder::new().spawn_scoped(scope, worker)
        });
        // The caller drains the queue even when no thread could start.
        let mut results = worker();
        for thread in threads {
            results.extend(thread.join().expect("parallel worker panicked"));
        }
        results
    });
    results.sort_unstable_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

/// An error that lists `failures` after `message`, if there are any.
pub fn failed(message: &str, failures: impl IntoIterator<Item = String>) -> Result<()> {
    let failures: Vec<String> = failures.into_iter().collect();
    if failures.is_empty() {
        return Ok(());
    }
    Err(err(format!("{message}: {}", failures.join(", "))))
}

fn start_workers<T>(limit: usize, mut spawn: impl FnMut() -> std::io::Result<T>) -> Vec<T> {
    (0..limit).map_while(|_| spawn().ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Condvar, Mutex};
    use std::time::Duration;

    #[test]
    fn keeps_the_order_of_the_items() {
        let items: Vec<u32> = (0..20).collect();
        let doubled = map(&items, 3, |&i| {
            // Later items finish first.
            thread::sleep(std::time::Duration::from_millis(u64::from(20 - i)));
            i * 2
        });
        assert_eq!(doubled, (0..20).map(|i| i * 2).collect::<Vec<_>>());
    }

    #[test]
    fn runs_up_to_the_limit_at_a_time() {
        let running = AtomicUsize::new(0);
        let started = Mutex::new(0);
        let ready = Condvar::new();
        map(&[(); 9], 3, |_| {
            assert!(running.fetch_add(1, Ordering::Relaxed) < 3);
            // Hold the first three jobs until they overlap, with a bounded wait.
            let mut count = started.lock().unwrap();
            *count += 1;
            ready.notify_all();
            let (_guard, timeout) = ready
                .wait_timeout_while(count, Duration::from_secs(2), |n| *n < 3)
                .unwrap();
            assert!(!timeout.timed_out());
            running.fetch_sub(1, Ordering::Relaxed);
        });
    }

    #[test]
    fn spawn_failure_keeps_started_workers_and_stops_spawning() {
        let mut attempts =
            [Ok(1), Err(std::io::Error::from_raw_os_error(libc::EAGAIN))].into_iter();
        assert_eq!(start_workers(3, || attempts.next().unwrap()), [1]);
    }

    #[test]
    fn runs_nothing_without_items() {
        assert!(map(&[] as &[()], 3, |_| unreachable!()).is_empty());
    }

    #[test]
    fn zero_limit_still_runs_all_items() {
        assert_eq!(map(&[1, 2, 3], 0, |item| item * 2), [2, 4, 6]);
    }
}
