//! [`HeldRunner`]: a [`TurnRunner`] that runs no turn until it is opened.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::{Turn, TurnOutcome, TurnRunner};

/// Runs turns on another runner once [`open`](Self::open) has been called, and holds each one
/// until then. The daemon holds its turns while the plugins it starts later are launched
/// ([`InstanceHost::starts_later`](crate::instances::InstanceHost::starts_later)): a message that
/// was queued before a restart is resumed, and a job that is due runs, as soon as the sessions and
/// the scheduler start, and a turn that finds the model of a plugin's provider not registered yet
/// would fail where it only needed to wait.
///
/// A held turn counts as started, as one that runs does: a shutdown that cancels it leaves its
/// inbox rows `started` for the next start's recovery.
pub struct HeldRunner {
    inner: Arc<dyn TurnRunner>,
    opened: CancellationToken,
}

impl HeldRunner {
    /// A runner that runs turns on `inner` after [`open`](Self::open).
    pub fn new(inner: Arc<dyn TurnRunner>) -> Self {
        Self {
            inner,
            opened: CancellationToken::new(),
        }
    }

    /// Lets the turns held so far, and every later one, run.
    pub fn open(&self) {
        self.opened.cancel();
    }
}

impl std::fmt::Debug for HeldRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldRunner")
            .field("open", &self.opened.is_cancelled())
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl TurnRunner for HeldRunner {
    async fn run_turn(&self, turn: Turn) -> TurnOutcome {
        // `biased`: an open runner hands every turn to `inner`, which handles a turn that was
        // cancelled already as it does without the hold.
        tokio::select! {
            biased;
            () = self.opened.cancelled() => {}
            () = turn.cancel.cancelled() => return TurnOutcome::Cancelled,
        }
        self.inner.run_turn(turn).await
    }
}
