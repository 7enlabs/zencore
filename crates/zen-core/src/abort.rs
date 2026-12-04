//! Cancellation handle for one agent run (embed-seam step 4).
//!
//! An [`AbortHandle`] is a cloneable, thread-safe "stop now" signal shared
//! by an agent, its tools (through `ToolContext`), and its sub-agents. The
//! embedding host (CLI Ctrl-C, Desktop Stop button) keeps a clone and calls
//! [`AbortHandle::abort`]; the agent loop races its long awaits (model
//! call, compaction, tool execution) against [`AbortHandle::aborted`] and
//! ends the turn with subtype `error_aborted`.
//!
//! Generations: `run_turn` at depth 0 calls [`AbortHandle::reset`] when a
//! turn starts, which bumps the generation and clears the flag. An abort
//! pressed between turns therefore cannot poison the next turn, and a
//! sub-agent (depth > 0) never resets, so a parent abort stays visible to
//! children already running. A future created by `aborted()` belongs to
//! the generation current at creation time; after a reset it never
//! resolves, which is correct: that wait belonged to the previous turn.
//!
//! Implemented with std primitives only (mutex + waker list) so zen-core
//! stays runtime-agnostic; the future works under any executor.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

struct State {
    generation: u64,
    aborted_generation: Option<u64>,
    wakers: Vec<Waker>,
}

struct Inner {
    state: Mutex<State>,
}

/// Cloneable cancellation signal for one agent run. See the module docs.
#[derive(Clone)]
pub struct AbortHandle {
    inner: Arc<Inner>,
}

impl Default for AbortHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl AbortHandle {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    generation: 0,
                    aborted_generation: None,
                    wakers: Vec::new(),
                }),
            }),
        }
    }

    /// Signal cancellation for the current generation. Idempotent within a
    /// generation; wakes every pending [`AbortHandle::aborted`] future of
    /// this generation.
    pub fn abort(&self) {
        let wakers = {
            let mut st = self.inner.state.lock().unwrap();
            st.aborted_generation = Some(st.generation);
            std::mem::take(&mut st.wakers)
        };
        for w in wakers {
            w.wake();
        }
    }

    /// Whether the current generation has been aborted.
    pub fn is_aborted(&self) -> bool {
        let st = self.inner.state.lock().unwrap();
        st.aborted_generation == Some(st.generation)
    }

    /// Start a fresh generation with the flag cleared. Called by the
    /// depth-0 agent at the start of each turn. Pending futures from older
    /// generations are woken so they re-poll, observe the generation
    /// change, and stay pending (their turn is over).
    pub fn reset(&self) {
        let wakers = {
            let mut st = self.inner.state.lock().unwrap();
            st.generation = st.generation.wrapping_add(1);
            st.aborted_generation = None;
            std::mem::take(&mut st.wakers)
        };
        for w in wakers {
            w.wake();
        }
    }

    /// A future that resolves when the generation current at creation
    /// time is aborted. Resolves immediately if already aborted.
    pub fn aborted(&self) -> Aborted {
        let generation = self.inner.state.lock().unwrap().generation;
        Aborted {
            inner: self.inner.clone(),
            generation,
        }
    }
}

/// Future returned by [`AbortHandle::aborted`].
pub struct Aborted {
    inner: Arc<Inner>,
    generation: u64,
}

impl Future for Aborted {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let mut st = self.inner.state.lock().unwrap();
        if st.aborted_generation == Some(self.generation) {
            return Poll::Ready(());
        }
        if st.generation != self.generation {
            // The generation this wait belonged to has ended without an
            // abort. Stay pending forever; the awaiting turn is gone.
            return Poll::Pending;
        }
        if !st.wakers.iter().any(|w| w.will_wake(cx.waker())) {
            st.wakers.push(cx.waker().clone());
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::Wake;

    #[derive(Default)]
    struct CountingWaker {
        wakes: AtomicUsize,
    }

    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn poll_once(fut: &mut Aborted, waker: &Arc<CountingWaker>) -> Poll<()> {
        let w = Waker::from(waker.clone());
        let mut cx = Context::from_waker(&w);
        Pin::new(fut).poll(&mut cx)
    }

    #[test]
    fn fresh_handle_is_not_aborted() {
        let h = AbortHandle::new();
        assert!(!h.is_aborted());
    }

    #[test]
    fn abort_sets_flag_and_is_idempotent() {
        let h = AbortHandle::new();
        h.abort();
        assert!(h.is_aborted());
        h.abort();
        assert!(h.is_aborted());
    }

    #[test]
    fn clones_share_the_signal() {
        let h = AbortHandle::new();
        let c = h.clone();
        c.abort();
        assert!(h.is_aborted());
    }

    #[test]
    fn reset_clears_flag_for_next_generation() {
        let h = AbortHandle::new();
        h.abort();
        assert!(h.is_aborted());
        h.reset();
        assert!(!h.is_aborted());
        h.abort();
        assert!(h.is_aborted());
    }

    #[test]
    fn future_pending_until_abort_then_ready_and_woken() {
        let h = AbortHandle::new();
        let waker = Arc::new(CountingWaker::default());
        let mut fut = h.aborted();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Pending);
        assert_eq!(waker.wakes.load(Ordering::SeqCst), 0);
        h.abort();
        assert!(
            waker.wakes.load(Ordering::SeqCst) >= 1,
            "abort() must wake the pending future"
        );
        assert_eq!(poll_once(&mut fut, &waker), Poll::Ready(()));
    }

    #[test]
    fn future_ready_immediately_when_already_aborted() {
        let h = AbortHandle::new();
        h.abort();
        let waker = Arc::new(CountingWaker::default());
        let mut fut = h.aborted();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Ready(()));
    }

    #[test]
    fn old_generation_future_never_resolves_after_reset() {
        let h = AbortHandle::new();
        let waker = Arc::new(CountingWaker::default());
        let mut fut = h.aborted();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Pending);
        h.reset();
        h.abort();
        assert!(h.is_aborted());
        // The pre-reset future belongs to the old generation: it must not
        // resolve even though the new generation is aborted.
        assert_eq!(poll_once(&mut fut, &waker), Poll::Pending);
    }

    #[test]
    fn new_generation_future_resolves_after_reset_and_abort() {
        let h = AbortHandle::new();
        h.abort();
        h.reset();
        let waker = Arc::new(CountingWaker::default());
        let mut fut = h.aborted();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Pending);
        h.abort();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Ready(()));
    }

    #[test]
    fn reset_wakes_pending_futures_to_repoll() {
        let h = AbortHandle::new();
        let waker = Arc::new(CountingWaker::default());
        let mut fut = h.aborted();
        assert_eq!(poll_once(&mut fut, &waker), Poll::Pending);
        h.reset();
        assert!(
            waker.wakes.load(Ordering::SeqCst) >= 1,
            "reset() must wake pending futures so they re-poll"
        );
    }
}
