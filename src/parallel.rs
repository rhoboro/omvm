//! Runs one operation on many items with a bounded number of threads.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

/// Runs `run` on each of `items`, up to `limit` at a time, and returns the results in
/// the order of `items`.
pub fn map<T: Sync, R: Send>(items: &[T], limit: usize, run: impl Fn(&T) -> R + Sync) -> Vec<R> {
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
    let mut results: Vec<(usize, R)> = thread::scope(|scope| {
        let workers: Vec<_> = (0..items.len().min(limit))
            .map(|_| scope.spawn(worker))
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().expect("parallel worker panicked"))
            .collect()
    });
    results.sort_by_key(|(i, _)| *i);
    results.into_iter().map(|(_, r)| r).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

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
        let peak = AtomicUsize::new(0);
        // Every round of 3 runs together, so the limit is reached.
        let barrier = Barrier::new(3);
        map(&[(); 9], 3, |_| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            barrier.wait();
            running.fetch_sub(1, Ordering::SeqCst);
            barrier.wait();
        });
        assert_eq!(peak.into_inner(), 3);
    }

    #[test]
    fn runs_nothing_without_items() {
        assert!(map(&[] as &[()], 3, |_| unreachable!()).is_empty());
    }
}
