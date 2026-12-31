//! The one move of each Gmail Account with an app password to Gmail's ids (docs/adr/0006), so an
//! email with several labels is one email. The server says that it is Gmail when the Account's
//! loop signs in (`Backends::on_gmail_ids`); then the engine asks for the ids while the loop runs
//! (`Engine::list_gmail_ids`), switches in one step (`Engine::switch_to_gmail`), and the loop
//! starts again with Gmail's extensions.
//!
//! - Offline, a server fault or a label that does not open: the list tries again after a
//!   back-off, and asks only for what is missing.
//! - Work that must go first (queued changes, a send, draft copies): the switch looks again each
//!   minute, and the log names the work each hour. The Account syncs as before in the meantime.
//! - Any other error: the Account keeps its ids, and the next sign-in of its loop tries again.

use std::collections::BTreeSet;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use hyperbox_backends::can_use_gmail_ids;
use hyperbox_core::contract::Result;
use hyperbox_core::contract::model::AccountId;
use hyperbox_sync::{DEFAULT_POLL, Switched};

use super::Service;

/// The first wait after a failed list; it doubles up to `LONGEST`.
const FIRST_WAIT: Duration = Duration::from_secs(60);
const LONGEST: Duration = Duration::from_secs(60 * 60);
/// The wait for work of the Account. The look at the queue is local.
const WORK_WAIT: Duration = Duration::from_secs(60);

/// The Accounts whose move runs: one move per Account.
static MOVING: Mutex<BTreeSet<AccountId>> = Mutex::new(BTreeSet::new());

impl Service {
    /// Moves each Account whose server says that it is Gmail, from now on.
    pub(super) fn watch_for_gmail(&'static self) {
        self.backends.on_gmail_ids(move |id| {
            let moving = || MOVING.lock().unwrap_or_else(PoisonError::into_inner);
            if !moving().insert(id) {
                return;
            }
            self.spawn(async move {
                match self.move_to_gmail_ids(id).await {
                    Ok(true) => log::info!("account {} uses the ids of Gmail", id.0),
                    Ok(false) => {}
                    Err(e) => log::warn!("account {} keeps its ids for now: {e}", id.0),
                }
                moving().remove(&id);
            });
        });
    }

    /// Returns whether the Account moved now.
    async fn move_to_gmail_ids(&self, id: AccountId) -> Result<bool> {
        let mut wait = FIRST_WAIT;
        let mut waited = 0;
        loop {
            // A new Account can sign in before it is published.
            let changing = self.account_changes.lock().await;
            let Some(account) = self.account(id).filter(can_use_gmail_ids) else {
                return Ok(false);
            };
            drop(changing);
            let gmail = self.backends.gmail_ids(&account)?;
            let listed = self.engine.list_gmail_ids(id, gmail.as_ref()).await;
            let switched = match listed {
                Ok(()) => self.switch_account_to_gmail(id, gmail).await,
                Err(e) => Err(e),
            };
            match switched {
                Ok(None) => return Ok(false),
                Ok(Some(Switched::Done)) => return Ok(true),
                Ok(Some(Switched::Waits(what))) => {
                    waited += 1;
                    if waited % 60 == 0 {
                        log::warn!("account {}: the ids of Gmail wait for {what}", id.0);
                    }
                    tokio::time::sleep(WORK_WAIT).await;
                }
                Err(e) if e.is_transient() => {
                    log::info!("account {}: the ids of Gmail wait: {e}", id.0);
                    tokio::time::sleep(wait).await;
                    wait = (wait * 2).min(LONGEST);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Switches the Account and starts its loop with Gmail's extensions, under one lock: no other
    /// change of the record can come between and write the old one back. `None`: it was removed.
    async fn switch_account_to_gmail(
        &self,
        id: AccountId,
        gmail: std::sync::Arc<dyn hyperbox_sync::GmailIds>,
    ) -> Result<Option<Switched>> {
        let _changing = self.account_changes.lock().await;
        if !self.has_account(id) {
            return Ok(None);
        }
        let folder = self.engine.selected_folder(id);
        let switched = self.engine.switch_to_gmail(id, gmail).await?;
        if switched == Switched::Done {
            let account = self.publish_switched(id).await?;
            let session = self.backends.build(&account)?;
            self.engine.start(id, session, DEFAULT_POLL)?;
            self.engine.select_folder(id, folder);
        }
        Ok(Some(switched))
    }
}
