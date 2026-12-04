//! The deadline a wait for machine-local state or for git keeps to.
//!
//! A hook, or a search's preflight, runs ahead of what the agent or the
//! person asked for, within a budget: the hook's timeout, the preflight's
//! 750 ms. A wait in it for a lock another process holds, or for a git that
//! is slow to answer, must not outlast that budget, or the agent's tool call
//! and the person's prompt wait for it. Such a caller runs its work with its
//! deadline in force ([`scope`], [`within`]): every such wait then ends by
//! it, and one that runs out is handled as a wait that gave up always was
//! (the work is left for a background run). Work with no deadline (the
//! keeper, a hook's worker, a scan run from the command line) waits as long
//! as each wait allows.

use std::cell::Cell;
use std::future::Future;
use std::time::{Duration, Instant};

tokio::task_local! {
    static TASK_DEADLINE: Instant;
}

thread_local! {
    static THREAD_DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// The deadline in force here: on this thread, or in this task.
pub fn current() -> Option<Instant> {
    THREAD_DEADLINE
        .with(Cell::get)
        .or_else(|| TASK_DEADLINE.try_with(|deadline| *deadline).ok())
}

/// A wait of at most `wait`, cut to what is left before the deadline in
/// force: nothing once it has passed.
pub fn bound(wait: Duration) -> Duration {
    match current() {
        Some(deadline) => wait.min(deadline.saturating_duration_since(Instant::now())),
        None => wait,
    }
}

/// Run `future` with its waits ending by `deadline`, or by an earlier one
/// already in force.
pub async fn scope<F: Future>(deadline: Instant, future: F) -> F::Output {
    let deadline = current().map_or(deadline, |outer| outer.min(deadline));
    TASK_DEADLINE.scope(deadline, future).await
}

/// Run `operation` on this thread with `deadline` in force (`None`: the
/// waits are a background run's).
pub fn within<T>(deadline: Option<Instant>, operation: impl FnOnce() -> T) -> T {
    struct Restore(Option<Instant>);
    impl Drop for Restore {
        fn drop(&mut self) {
            THREAD_DEADLINE.with(|deadline| deadline.set(self.0));
        }
    }
    let _restore = Restore(THREAD_DEADLINE.with(|current| current.replace(deadline)));
    operation()
}

/// `tokio::task::spawn_blocking`, with the caller's deadline in force on the
/// thread that runs `operation`.
pub fn spawn_blocking<T: Send + 'static>(
    operation: impl FnOnce() -> T + Send + 'static,
) -> tokio::task::JoinHandle<T> {
    let deadline = current();
    tokio::task::spawn_blocking(move || within(deadline, operation))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_is_cut_to_the_deadline_in_force_and_only_there() {
        assert_eq!(bound(Duration::from_secs(10)), Duration::from_secs(10));
        let passed = Instant::now();
        within(Some(passed), || {
            assert_eq!(bound(Duration::from_secs(10)), Duration::ZERO);
        });
        within(Some(Instant::now() + Duration::from_secs(60)), || {
            assert_eq!(bound(Duration::from_secs(10)), Duration::from_secs(10));
            assert!(bound(Duration::from_secs(120)) <= Duration::from_secs(60));
        });
        assert_eq!(current(), None);
    }

    #[tokio::test]
    async fn a_task_deadline_reaches_its_blocking_work_and_the_earlier_one_wins() {
        let later = Instant::now() + Duration::from_secs(60);
        let earlier = Instant::now() + Duration::from_secs(30);
        let seen = scope(later, async move {
            scope(earlier, async { spawn_blocking(current).await.unwrap() }).await
        })
        .await;
        assert_eq!(seen, Some(earlier));
        assert_eq!(spawn_blocking(current).await.unwrap(), None);
    }
}
