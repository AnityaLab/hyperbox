//! Changes of a folder itself: the person hides it or shows it again. The store has the change at
//! once, and it waits here until the server has it.
//!
//! What each part does:
//! - A click writes a row ([`State::hide_folders`]). The opposite click before the row went out
//!   removes it, so the server hears nothing.
//! - A row goes out as `sent`, one at a time, in the order of the clicks. When it is still here
//!   later (no connection, a restart), nobody knows what the server did, so the next try asks for
//!   the folder list first. The opposite click on a sent row waits for its answer.
//! - The list of a sync does not undo a change that waits ([`Queue::keep_folder_changes`]). A list
//!   request and a change never run together: both hold `Signals::page_gate`.
//!
//! The first hide of an account that has no hidden folder is special on some servers: the adapter
//! then marks all the other folders as shown (IMAP: one subscription for each). Cut in the middle,
//! the server hides folders that the person did not touch. So they stay in the list, and the next
//! try shows them again on the server before it goes on.

use hyperbox_core::contract::model::{AccountId, Folder, FolderId};
use hyperbox_core::contract::source::RemoteFolder;
use hyperbox_core::contract::{Error, Result};
use hyperbox_core::groups::stops_account;
use rusqlite::{OptionalExtension, Row, params};
use std::collections::HashMap;
use std::sync::atomic::Ordering;

use crate::Event;
use crate::account::Worker;
use crate::db::State;
use crate::jobs::{MAX_ATTEMPTS, wait_after};
use crate::queue::{Db as _, Queue};

/// `click`: the changes of one click. `alone`: no folder of the account was hidden when it went
/// out. Made at each open of the queue file (`Queue::open`), so an older Hyperbox still opens the
/// file.
pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS folder_changes (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    account INTEGER NOT NULL,
    remote_id TEXT NOT NULL,
    hidden INTEGER NOT NULL,
    click INTEGER NOT NULL,
    sent INTEGER NOT NULL DEFAULT 0,
    alone INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 0,
    next_at INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS folder_changes_by_account ON folder_changes (account, id);";

#[derive(Clone, Debug)]
struct FolderChange {
    id: i64,
    remote_id: String,
    hidden: bool,
    click: i64,
    sent: bool,
    alone: bool,
    attempts: u32,
    next_at: i64,
}

impl FolderChange {
    fn of(row: &Row) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            remote_id: row.get(1)?,
            hidden: row.get(2)?,
            click: row.get(3)?,
            sent: row.get(4)?,
            alone: row.get(5)?,
            attempts: row.get(6)?,
            next_at: row.get(7)?,
        })
    }
}

impl Queue {
    /// The changes of an Account, the oldest first.
    fn folder_changes(&self, account: AccountId) -> Result<Vec<FolderChange>> {
        self.conn
            .prepare_cached(
                "SELECT id, remote_id, hidden, click, sent, alone, attempts, next_at
                 FROM folder_changes WHERE account = ? ORDER BY id",
            )
            .db()?
            .query_map([account.0], FolderChange::of)
            .db()?
            .collect::<rusqlite::Result<_>>()
            .db()
    }

    /// When the oldest change may go out. The others wait for it.
    pub(crate) fn next_folder_change_due(&self, account: AccountId) -> Result<Option<i64>> {
        self.conn
            .prepare_cached(
                "SELECT next_at FROM folder_changes WHERE account = ? ORDER BY id LIMIT 1",
            )
            .db()?
            .query_row([account.0], |r| r.get(0))
            .optional()
            .db()
    }

    fn add_folder_changes(
        &mut self,
        account: AccountId,
        folders: &[&Folder],
        hidden: bool,
    ) -> Result<()> {
        let tx = self.conn.transaction().db()?;
        {
            let mut cancel = tx
                .prepare_cached(
                    "DELETE FROM folder_changes
                     WHERE account = ? AND remote_id = ? AND NOT sent AND hidden <> ?",
                )
                .db()?;
            let mut add = tx
                .prepare_cached(
                    "INSERT INTO folder_changes (account, remote_id, hidden, click)
                     VALUES (?, ?, ?, ?)",
                )
                .db()?;
            let click: i64 = tx
                .query_row(
                    "SELECT coalesce(max(click), 0) + 1 FROM folder_changes",
                    [],
                    |r| r.get(0),
                )
                .db()?;
            for folder in folders {
                let id = &folder.remote_id;
                if cancel.execute(params![account.0, id, hidden]).db()? == 0 {
                    add.execute(params![account.0, id, hidden, click]).db()?;
                }
            }
        }
        tx.commit().db()
    }

    fn mark_folder_change_sent(&self, id: i64, alone: bool) -> Result<()> {
        self.conn
            .execute(
                "UPDATE folder_changes SET sent = 1, alone = ? WHERE id = ?",
                params![alone, id],
            )
            .db()
            .map(drop)
    }

    fn folder_change_waits(&self, id: i64, attempts: u32, next_at: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE folder_changes SET attempts = ?, next_at = ? WHERE id = ?",
                params![attempts, next_at, id],
            )
            .db()
            .map(drop)
    }

    fn end_folder_change(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM folder_changes WHERE id = ?", [id])
            .db()
            .map(drop)
    }

    /// `change` takes the place of the later click `later`.
    fn replace_folder_change(&mut self, change: &FolderChange, later: i64) -> Result<()> {
        let tx = self.conn.transaction().db()?;
        tx.execute(
            "UPDATE folder_changes SET hidden = ?, click = ? WHERE id = ?",
            params![change.hidden, change.click, change.id],
        )
        .db()?;
        tx.execute("DELETE FROM folder_changes WHERE id = ?", [later])
            .db()?;
        tx.commit().db()
    }

    fn click_was_told(&self, account: AccountId, click: i64) -> Result<()> {
        self.conn
            .execute(
                "UPDATE folder_changes SET click = ? WHERE account = ? AND click = ?",
                params![TOLD, account.0, click],
            )
            .db()
            .map(drop)
    }

    /// Puts the changes that wait on top of a folder list of the server. `before`: the stored
    /// list, for the folders that a cut first hide took out of the list.
    pub(crate) fn keep_folder_changes(
        &self,
        account: AccountId,
        before: &[Folder],
        now: &mut [RemoteFolder],
    ) -> Result<()> {
        let changes = self.folder_changes(account)?;
        if changes.is_empty() {
            return Ok(());
        }
        // The last one of a folder counts.
        let wanted: HashMap<&str, bool> =
            changes.iter().map(|c| (&*c.remote_id, c.hidden)).collect();
        let cut = changes.iter().any(|c| c.sent && c.alone);
        for folder in now {
            if let Some(&hidden) = wanted.get(&*folder.remote_id) {
                folder.hidden = hidden;
            } else if cut && shown(before, &folder.remote_id) {
                folder.hidden = false;
            }
        }
        Ok(())
    }
}

fn shown(folders: &[Folder], remote_id: &str) -> bool {
    let mut folders = folders.iter();
    folders.any(|f| f.remote_id == remote_id && !f.hidden)
}

/// Writes the stored list again with other hidden folders.
fn save_hidden(
    s: &mut State,
    account: AccountId,
    folders: &[Folder],
    hidden: impl Fn(&Folder) -> bool,
) -> Result<()> {
    let parents: HashMap<FolderId, &str> = folders.iter().map(|f| (f.id, &*f.remote_id)).collect();
    let list: Vec<RemoteFolder> = folders
        .iter()
        .map(|f| RemoteFolder {
            remote_id: f.remote_id.clone(),
            name: f.name.clone(),
            role: f.role,
            parent: f.parent.and_then(|p| parents.get(&p).map(|&p| p.into())),
            holds_mail: f.holds_mail,
            hidden: hidden(f),
            order: f.order,
            rights: f.rights,
        })
        .collect();
    s.store.set_folders(account, &list).map(drop)
}

/// Hides folders or shows them. Gives the ones that changed: a folder of the provider and a row
/// without mail never do.
pub(crate) fn hide(
    s: &mut State,
    account: AccountId,
    ids: &[FolderId],
    hidden: bool,
) -> Result<Vec<FolderId>> {
    let folders = s.store.folders(account)?;
    let changes =
        |f: &&Folder| ids.contains(&f.id) && f.role.is_none() && f.holds_mail && f.hidden != hidden;
    let changed: Vec<&Folder> = folders.iter().filter(changes).collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    // The queue first: after a stop between the two, the next sync puts the change in the store.
    s.queue.add_folder_changes(account, &changed, hidden)?;
    let changed: Vec<FolderId> = changed.iter().map(|f| f.id).collect();
    save_hidden(s, account, &folders, |f| {
        if changed.contains(&f.id) {
            hidden
        } else {
            f.hidden
        }
    })?;
    Ok(changed)
}

/// The oldest change that may go out now, marked as sent.
fn claim(s: &mut State, account: AccountId, now: i64) -> Result<Option<FolderChange>> {
    let changes = s.queue.folder_changes(account)?;
    let Some(next) = changes.first().filter(|c| c.next_at <= now) else {
        return Ok(None);
    };
    let mut next = next.clone();
    if next.sent {
        // Only the last click counts now.
        if let Some(later) = later(&changes, &next) {
            (next.hidden, next.click) = (later.hidden, later.click);
            s.queue.replace_folder_change(&next, later.id)?;
        }
    } else {
        // Hidden on the server: not the ones that only wait here.
        let waits = |f: &Folder| changes.iter().any(|c| c.remote_id == f.remote_id);
        let folders = s.store.folders(account)?;
        let alone = next.hidden && !folders.iter().any(|f| f.hidden && !waits(f));
        s.queue.mark_folder_change_sent(next.id, alone)?;
    }
    Ok(Some(next))
}

/// The opposite click that came after a change went out.
fn later<'a>(changes: &'a [FolderChange], change: &FolderChange) -> Option<&'a FolderChange> {
    changes
        .iter()
        .find(|c| c.id > change.id && c.remote_id == change.remote_id)
}

/// The server refuses a change for good: the folder goes back. Gives it when the person has
/// to hear of it: not for the second one of the same click, and not when a later click already
/// asked for the old state.
fn refuse(s: &mut State, account: AccountId, change: &FolderChange) -> Result<Option<Folder>> {
    let changes = s.queue.folder_changes(account)?;
    if let Some(later) = later(&changes, change) {
        s.queue.end_folder_change(later.id)?;
        s.queue.end_folder_change(change.id)?;
        return Ok(None);
    }
    let folders = s.store.folders(account)?;
    save_hidden(s, account, &folders, |f| {
        if f.remote_id == change.remote_id {
            !change.hidden
        } else {
            f.hidden
        }
    })?;
    s.queue.end_folder_change(change.id)?;
    if change.click == TOLD {
        return Ok(None);
    }
    s.queue.click_was_told(account, change.click)?;
    let mut folders = folders.into_iter();
    Ok(folders.find(|f| f.remote_id == change.remote_id))
}

/// The `click` of the changes whose click had a refusal: the person heard of it.
const TOLD: i64 = -1;

impl Worker {
    /// Sends the changes that may go. An error that is the account's stops it; a server that
    /// fails one change makes the later ones wait too, and is no error of the account.
    pub(crate) async fn send_folder_changes(&self) -> Result<()> {
        let account = self.account;
        loop {
            let now = self.clock.now_ms();
            let Some(change) = self.db.call(move |s| claim(s, account, now)).await? else {
                return Ok(());
            };
            let id = change.id;
            match self.send_folder_change(&change).await {
                Ok(()) | Err(Error::NotFound(_)) => {
                    self.db.call(move |s| s.queue.end_folder_change(id)).await?;
                }
                Err(error) if stops_account(&error) => {
                    if matches!(error, Error::Storage(_)) {
                        self.jobs_wait_for_keyring.store(true, Ordering::SeqCst);
                    }
                    if let Error::Server {
                        retry_after: Some(secs),
                        ..
                    } = &error
                    {
                        let wait = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX);
                        let (attempts, next_at) = (change.attempts, now.saturating_add(wait));
                        self.db
                            .call(move |s| s.queue.folder_change_waits(id, attempts, next_at))
                            .await?;
                    }
                    return Err(error);
                }
                Err(error @ Error::Server { .. }) => {
                    // While the server fails as a whole, no try counts.
                    let counts = self.sync_works.load(Ordering::SeqCst);
                    let attempts = change.attempts + u32::from(counts);
                    if attempts >= MAX_ATTEMPTS {
                        self.refuse_folder_change(change, &error).await?;
                        continue;
                    }
                    log::warn!("account {}: a folder change waits: {error}", account.0);
                    let next_at = now + wait_after(attempts.max(1)).as_millis() as i64;
                    self.db
                        .call(move |s| s.queue.folder_change_waits(id, attempts, next_at))
                        .await?;
                    return Ok(());
                }
                Err(error) => self.refuse_folder_change(change, &error).await?,
            }
        }
    }

    async fn send_folder_change(&self, change: &FolderChange) -> Result<()> {
        let (account, folder) = (self.account, &*change.remote_id);
        if !change.sent {
            return self.source.set_hidden(folder, change.hidden).await;
        }
        let server = self.source.folders().await?;
        if change.alone {
            let stored = self.db.call(move |s| s.store.folders(account)).await?;
            for other in server.iter().filter(|f| f.hidden && f.remote_id != folder) {
                if shown(&stored, &other.remote_id) {
                    match self.source.set_hidden(&other.remote_id, false).await {
                        Ok(()) | Err(Error::NotFound(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
        }
        match server.iter().find(|f| f.remote_id == folder) {
            Some(now) if now.hidden != change.hidden => {
                self.source.set_hidden(folder, change.hidden).await
            }
            _ => Ok(()),
        }
    }

    async fn refuse_folder_change(&self, change: FolderChange, error: &Error) -> Result<()> {
        let account = self.account;
        log::warn!(
            "account {}: the server refused a folder change: {error}",
            account.0
        );
        let hidden = change.hidden;
        let told = self.db.call(move |s| refuse(s, account, &change)).await?;
        self.emit(Event::ThreadsChanged { account });
        if let Some(folder) = told {
            self.emit(Event::FolderRefused {
                account,
                folder: folder.id,
                name: folder.name,
                hidden,
            });
        }
        Ok(())
    }
}
