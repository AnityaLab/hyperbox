//! The lane of the changes of one Account: a task beside the mail loop (`account.rs`) that sends
//! the queue while that loop reads the server, for a source where the two can run together
//! ([`Worker::two_lanes`]). For any other source it does nothing, and the mail loop sends the queue
//! between its pages.
//!
//! Each lane does one thing at a time: this one a slice of the queue under `Signals::changes`, the
//! other one a read under `Signals::reads`. What keeps an answer of the one from undoing the other
//! is in `finished.rs`, and docs/adr/0033 goes through each case.
//!
//! It has its own back-off, as the Outbox (`outbox_lane.rs`). Only what a person must help with
//! stops both lanes ([`Worker::person_must_help`]).

use std::sync::atomic::Ordering;

use hyperbox_core::contract::{Error, Result};
use tokio::time::Instant;

use crate::account::{Batch, MAX_SLEEP, Worker};
use crate::clock::Backoff;
use crate::{AccountState, Service};

impl Worker {
    /// Sends the queue until the task is stopped.
    pub(crate) async fn run_changes(&self) {
        let mut source = self.capabilities.subscribe();
        let mut backoff = Backoff::default();
        let mut offline = false;
        let mut batch = Batch::default();
        loop {
            while !self.two_lanes() {
                if source.changed().await.is_err() {
                    return;
                }
            }
            while self.person_must_help() {
                self.signals.kick_changes.notified().await;
            }
            self.jobs_wait_for_sync.store(false, Ordering::SeqCst);
            let sent = self.slice_of_changes(&mut batch).await;
            self.signals
                .changing
                .store(matches!(sent, Ok(true)), Ordering::SeqCst);
            if let Ok(true) = sent {
                backoff.reset();
                offline = false;
                self.report_changes(None);
                continue;
            }
            batch = Batch::default();
            let deadline = match sent {
                Ok(_) => {
                    backoff.reset();
                    offline = false;
                    self.report_changes(None);
                    if self.jobs_ask_for_sync.swap(false, Ordering::SeqCst) {
                        self.signals.wake.notify_one();
                    }
                    self.next_send_of_changes().await
                }
                Err(e @ Error::Blocked { .. }) => {
                    self.block(Service::Mail, &e);
                    self.report_changes(None);
                    // The mail loop says it, and waits too.
                    self.signals.wake.notify_one();
                    continue;
                }
                Err(Error::Auth(reason)) => {
                    log::info!("account {}: sign-in needed: {reason}", self.account.0);
                    self.report_changes(Some(AccountState::SignInNeeded));
                    self.signals.wake.notify_one();
                    continue;
                }
                Err(e) => self.wait_after_error(e, &mut backoff, &mut offline),
            };
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => {}
                () = self.signals.kick_changes.notified() => {}
            }
        }
    }

    /// The time of the next try. The person sees the error, unless it does not count
    /// (`Worker::end_group`): then the last sync failed, and the mail loop says why. Its next good
    /// sync wakes this lane.
    fn wait_after_error(
        &self,
        error: Error,
        backoff: &mut Backoff,
        offline: &mut bool,
    ) -> Instant {
        log::warn!("account {}: actions: {error}", self.account.0);
        if !error.is_transient() {
            self.report_changes(Some(AccountState::Failed(error)));
            return Instant::now() + self.poll;
        }
        if !self.jobs_wait_for_sync.load(Ordering::SeqCst) {
            self.report_changes(Some(AccountState::Offline(error.clone())));
        }
        // The mail looks once now, not at its next poll.
        if matches!(error, Error::Offline(_))
            && !std::mem::replace(offline, true)
            && self.state() == Some(AccountState::Idle)
        {
            self.signals.wake.notify_one();
        }
        let retry_after = match error {
            Error::Server { retry_after, .. } => retry_after,
            _ => None,
        };
        Instant::now() + backoff.next(retry_after)
    }

    async fn next_send_of_changes(&self) -> Instant {
        let latest = Instant::now() + MAX_SLEEP;
        let next: Result<Option<i64>> = self.next_change().await;
        match next {
            Ok(Some(ms)) => latest.min(self.clock.instant(ms)),
            Ok(None) => latest,
            Err(e) => {
                log::warn!("account {}: the next actions: {e}", self.account.0);
                latest
            }
        }
    }
}
