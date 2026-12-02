//! What `aptitude run` does beyond running one YAML test:
//!
//! - [`variant`]: `--without <item>`, the three-arm comparison (as-is, without context,
//!   without the item) on the stats vocabulary, with ledger reuse.
//! - [`store`]: the ledger runs `--without` reuses, matched to the steering a run sees.
//! - [`triggers`]: trigger files (`tests/<skill>/triggers.yaml`) as a test kind, with rate
//!   thresholds.
//! - [`changed`]: `--changed[=<ref>]`, the tests and trigger files covering changed steering.
//! - [`plan`]: what a run would start (runs, reused runs, estimated tokens) and the caps.

pub mod changed;
pub mod plan;
pub mod store;
pub mod triggers;
pub mod variant;

/// `f(worker, item)` for every item on up to `workers` threads (worker `w` passes `w`, so
/// a worker can own a slot); results in item order. A panic in `f` propagates.
pub fn parallel_map<T: Sync, R: Send>(items: &[T], workers: usize, f: impl Fn(usize, &T) -> R + Sync) -> Vec<R> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let next = AtomicUsize::new(0);
    let results = std::sync::Mutex::new((0..items.len()).map(|_| None).collect::<Vec<Option<R>>>());
    std::thread::scope(|scope| {
        for w in 0..workers.min(items.len()) {
            let (next, results, f) = (&next, &results, &f);
            scope.spawn(move || loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(item) = items.get(i) else { break };
                let r = f(w, item);
                results.lock().unwrap()[i] = Some(r);
            });
        }
    });
    results.into_inner().unwrap().into_iter().flatten().collect()
}
