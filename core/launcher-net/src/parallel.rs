//! Bounded worker threads for hashing many files.

use std::sync::atomic::{AtomicUsize, Ordering};

const MAX_WORKERS: usize = 16;

/// Applies `work` to every item on up to [`MAX_WORKERS`] threads. Results keep
/// the order of `items`; a panic in `work` reaches the caller.
pub(crate) fn map<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let workers = std::thread::available_parallelism()
        .map_or(4, |threads| threads.get())
        .min(items.len())
        .min(MAX_WORKERS);
    if workers <= 1 {
        return items.iter().map(work).collect();
    }
    let next = AtomicUsize::new(0);
    let mut results: Vec<(usize, R)> = std::thread::scope(|scope| {
        let threads: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(item) = items.get(index) else {
                            return done;
                        };
                        done.push((index, work(item)));
                    }
                })
            })
            .collect();
        threads
            .into_iter()
            .flat_map(|thread| {
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_the_order_of_the_items() {
        assert!(map(&[] as &[u32], |n| n * 2).is_empty());
        assert_eq!(map(&[7], |n| n * 2), [14]);
        let items: Vec<u32> = (0..500).collect();
        let doubled = map(&items, |n| {
            if n % 50 == 0 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            n * 2
        });
        assert_eq!(doubled, items.iter().map(|n| n * 2).collect::<Vec<_>>());
    }

    #[test]
    #[should_panic(expected = "broken item")]
    fn a_panic_reaches_the_caller() {
        map(&[1, 2, 3], |n| assert_ne!(*n, 2, "broken item"));
    }
}
