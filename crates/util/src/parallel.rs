//! One thread per item, results in the order the items were in.

/// Run `run(0..n)` on `n` threads and collect what they returned, in order.
///
/// Each thread gets its index. Results come back in index order, not finish
/// order. `n == 1` runs inline on the calling thread instead of spawning.
///
/// # Panics
/// A panic inside `run` propagates here instead of being swallowed.
pub fn map_indexed<T: Send>(n: usize, run: impl Fn(usize) -> T + Sync) -> Vec<T> {
    if n == 1 {
        return vec![run(0)];
    }
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..n)
            .map(|i| {
                // Shadowed as a reference: a closure capturing `&impl Fn` is
                // Send when the closure is Sync.
                let run = &run;
                scope.spawn(move || run(i))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 0 is the slowest thread, so a completion-ordered implementation
    /// fails this instead of passing by luck.
    #[test]
    fn results_are_in_the_order_the_items_were() {
        let out = map_indexed(8, |i| {
            std::thread::sleep(std::time::Duration::from_millis(if i == 0 {
                20
            } else {
                1
            }));
            i * 10
        });
        assert_eq!(out, vec![0, 10, 20, 30, 40, 50, 60, 70]);
    }

    #[test]
    fn the_small_batches_are_the_ordinary_ones() {
        let here = std::thread::current().id();
        let out = map_indexed(1, |i| (i, std::thread::current().id()));
        assert_eq!(out, vec![(0, here)], "one item must not spawn");
        assert_eq!(map_indexed(0, |i: usize| i), Vec::<usize>::new());
    }
}
