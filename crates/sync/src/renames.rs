//! A new name of a Folder. The server gives it, so this waits and does not work offline.
//!
//! A rename that began must end, also after a stop: in Gmail each label inside has its own
//! request. So a row stands here from before the call until the end or an error. Each sync
//! finishes it before it asks for the folders, so the store never gets half of a rename.
//!
//! A list that the server wrote before the rename can arrive after it. It must not bring the old
//! name back.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use hyperbox_core::contract::model::{AccountId, Folder, FolderId};
use hyperbox_core::contract::source::RemoteFolder;
use hyperbox_core::contract::{Error, Result};
use rusqlite::{OptionalExtension, params};
use tokio::time::Instant;

use crate::Event;
use crate::account::Worker;
use crate::new_folders::{as_remote, clean_name};
use crate::queue::{Db as _, Queue};

/// The rename of an account that is not done yet: one at a time.
pub(crate) const SCHEMA: &str = "CREATE TABLE folder_renames (
    account INTEGER PRIMARY KEY,
    remote_id TEXT NOT NULL,
    name TEXT NOT NULL
);";

/// A list with the old name after this time is a new rename of another device.
const SETTLED: Duration = Duration::from_secs(2 * 60);

struct Recent {
    remote_id: String,
    /// The names that an old list can still have.
    old: Vec<String>,
    new: String,
    at: Instant,
}

/// The renames that the next lists can contradict.
#[derive(Default, Clone)]
pub(crate) struct Renames(Arc<Mutex<Vec<Recent>>>);

impl Renames {
    fn lock(&self) -> MutexGuard<'_, Vec<Recent>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn add(&self, at: Instant, remote_id: &str, old: String, new: &str) {
        let mut all = self.lock();
        let before = all.iter().position(|r| r.remote_id == remote_id);
        let mut names = before.map_or_else(Vec::new, |at| all.remove(at).old);
        names.push(old);
        names.retain(|name| name != new);
        all.push(Recent {
            remote_id: remote_id.to_owned(),
            old: names,
            new: new.to_owned(),
            at,
        });
    }

    /// Gives the folders of `list` their new names. One with another name ends this: the server
    /// has the rename, or another device made the next one.
    pub fn apply(&self, now: Instant, list: &mut [RemoteFolder]) {
        self.lock().retain(|recent| {
            if now.duration_since(recent.at) >= SETTLED {
                return false;
            }
            let row = list.iter_mut().find(|f| f.remote_id == recent.remote_id);
            let Some(row) = row else {
                return true;
            };
            let late = recent.old.contains(&row.name);
            if late {
                row.name.clone_from(&recent.new);
            }
            late
        });
    }
}

impl Queue {
    fn folder_rename(&self, account: AccountId) -> Result<Option<(String, String)>> {
        self.conn
            .prepare_cached("SELECT remote_id, name FROM folder_renames WHERE account = ?")
            .db()?
            .query_row([account.0], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
            .db()
    }

    fn start_folder_rename(&self, account: AccountId, remote_id: &str, name: &str) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO folder_renames (account, remote_id, name) VALUES (?, ?, ?)",
                params![account.0, remote_id, name],
            )
            .db()
            .map(drop)
    }

    fn end_folder_rename(&self, account: AccountId) -> Result<()> {
        self.conn
            .execute("DELETE FROM folder_renames WHERE account = ?", [account.0])
            .db()
            .map(drop)
    }
}

impl Worker {
    pub(crate) async fn rename_folder(&self, folder: FolderId, name: &str) -> Result<Folder> {
        let account = self.account;
        let name = clean_name(name)?.to_owned();
        let _turn = self.rename_turn.lock().await;
        // Two halves in one tree would be hard to finish.
        self.finish_rename().await?;

        let wanted = name.clone();
        let remote_id = self
            .db
            .call(move |s| {
                let folders = s.store.folders(account)?;
                let found = folders.into_iter().find(|f| f.id == folder);
                let found =
                    found.ok_or_else(|| Error::NotFound("The folder is not there.".into()))?;
                s.queue
                    .start_folder_rename(account, &found.remote_id, &wanted)?;
                Ok(found.remote_id)
            })
            .await?;
        let done = match self.source.rename_folder(&remote_id, &name).await {
            Ok(folder) => folder.name == name,
            Err(error) => {
                self.db
                    .call(move |s| s.queue.end_folder_rename(account))
                    .await?;
                return Err(error);
            }
        };
        let (at, recent) = (Instant::now(), self.renames.clone());
        let saved = self
            .db
            .call(move |s| {
                let mut list = as_remote(&s.store.folders(account)?);
                let gone = || Error::NotFound("The folder is not there any more.".into());
                let row = list.iter_mut().find(|f| f.remote_id == remote_id);
                let row = row.ok_or_else(gone)?;
                let old = std::mem::replace(&mut row.name, name.clone());
                let saved = s.store.set_folders(account, &list)?;
                if done {
                    s.queue.end_folder_rename(account)?;
                }
                // In the same call as the store: the next list finds both or none.
                recent.add(at, &remote_id, old, &name);
                saved.into_iter().find(|f| f.id == folder).ok_or_else(gone)
            })
            .await?;
        self.emit(Event::ThreadsChanged { account });
        if !done {
            // The next sync finishes it.
            self.signals.wake.notify_one();
        }
        Ok(saved)
    }

    /// Before a list of the folders: an error says that the list can have half of a rename.
    pub(crate) async fn finish_rename_before_a_list(&self) -> Result<()> {
        // A rename that runs now ends by itself, and the source gives the final names until then.
        match self.rename_turn.try_lock() {
            Ok(_turn) => self.finish_rename().await,
            Err(_) => Ok(()),
        }
    }

    async fn finish_rename(&self) -> Result<()> {
        let account = self.account;
        let waiting = self.db.call(move |s| s.queue.folder_rename(account)).await;
        let Some((remote_id, name)) = waiting? else {
            return Ok(());
        };
        match self.source.rename_folder(&remote_id, &name).await {
            Ok(folder) if folder.name != name => {
                return Err(Error::Server {
                    message: "The rename of a folder is not finished.".into(),
                    retry_after: None,
                });
            }
            Ok(_) => {}
            // Another device deleted the folder, or made one with the name.
            Err(error @ (Error::NotFound(_) | Error::Rejected(_))) => {
                log::warn!("account {}: a rename stopped: {error}", account.0);
                let mut recent = self.renames.lock();
                recent.retain(|r| r.remote_id != remote_id);
            }
            Err(error) => return Err(error),
        }
        self.db
            .call(move |s| s.queue.end_folder_rename(account))
            .await
    }
}
