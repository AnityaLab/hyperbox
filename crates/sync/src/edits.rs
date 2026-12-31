//! The queue and the mail store have separate transactions. Journal the local projection
//! first, then commit its remote job only after the projection is durable. On rejection,
//! reconstruct that projection from the last known server values and the surviving jobs.
//! A change of many Messages takes the same three steps, one transaction each (the second is
//! one for each Account).

use std::collections::{BTreeMap, HashSet};

use hyperbox_core::contract::model::{AccountId, Flags, FolderId, MailBackend, MessageMeta};
use hyperbox_core::contract::source::Action;
use hyperbox_core::contract::store::{Edit, Store};
use hyperbox_core::contract::{Error, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::delta::{self, Places};
use crate::jobs::{self, Job, Queued, Target};
use crate::queue::{Db, Queue, json, parse};

pub const SCHEMA: &str = "
CREATE TABLE action_edits (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    account INTEGER NOT NULL, remote_id TEXT NOT NULL, edit TEXT NOT NULL
);
CREATE TABLE action_bases (
    account INTEGER NOT NULL, remote_id TEXT NOT NULL, flags TEXT, folders TEXT,
    PRIMARY KEY (account, remote_id)
) WITHOUT ROWID;
-- Pre-upgrade jobs have no trustworthy local before-image.
INSERT INTO action_bases(account,remote_id)
SELECT DISTINCT account,remote_id FROM actions WHERE remote_id IS NOT NULL;
CREATE TABLE action_reconcile (
    account INTEGER NOT NULL, remote_id TEXT NOT NULL, kind TEXT NOT NULL, scanned INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (account,remote_id,kind)
) WITHOUT ROWID;
";

/// Before version 18 the journal held one row (`CHECK (id = 1)`). An open row stays.
pub const SCHEMA_18: &str = "
CREATE TABLE action_edits_18 (
    id INTEGER PRIMARY KEY,
    account INTEGER NOT NULL, remote_id TEXT NOT NULL, edit TEXT NOT NULL
);
INSERT INTO action_edits_18 SELECT id, account, remote_id, edit FROM action_edits;
DROP TABLE action_edits;
ALTER TABLE action_edits_18 RENAME TO action_edits;
";

#[derive(Serialize, Deserialize)]
pub enum Projection {
    Flags(Flags),
    Folders(Vec<FolderId>),
    Moved(AfterMove),
}

#[derive(Clone, Serialize, Deserialize)]
pub enum AfterMove {
    Rename {
        new: String,
        target: Option<(Flags, Vec<FolderId>)>,
    },
    Hold {
        header: Option<String>,
        folder: Option<String>,
    },
    /// The server has no such Message any more (a permanent delete).
    Gone,
}

pub enum Resolution {
    Accepted(Option<AfterMove>),
    Rejected,
}

/// A server answer that gave the Message a new identity, in the store.
fn write_move(
    store: &mut dyn Store,
    account: AccountId,
    remote: &str,
    moved: &AfterMove,
) -> Result<()> {
    let AfterMove::Rename { new, target } = moved else {
        return Ok(());
    };
    match store.rename_message(account, remote, new) {
        Ok(()) | Err(Error::NotFound(_)) => {}
        Err(e) => return Err(e),
    }
    let Some((flags, folders)) = target else {
        return Ok(());
    };
    let edit = Edit {
        remote_id: new.clone(),
        flags: Some(*flags),
        folders: Some(folders.clone()),
    };
    match store.apply_edits(account, &[edit]) {
        Ok(()) | Err(Error::NotFound(_)) => Ok(()),
        Err(e) => Err(e),
    }
}

/// The local write is repeated safely. Publishing the merged job and removing the intent
/// share one transaction, including when the merge cancels an earlier move.
#[derive(Serialize, Deserialize)]
pub struct Intent {
    projection: Projection,
    submit: Option<Submit>,
    #[serde(default)]
    after_send: bool,
}

#[derive(Serialize, Deserialize)]
struct Submit {
    header: Option<String>,
    action: Action,
    flags: Flags,
    folders: Vec<FolderId>,
}

impl Submit {
    fn add(self, conn: &Connection, account: AccountId, remote_id: String) -> Result<()> {
        conn.prepare_cached("INSERT OR IGNORE INTO action_bases VALUES (?, ?, ?, ?)")
            .db()?
            .execute(params![
                account.0,
                remote_id,
                json(&self.flags)?,
                json(&self.folders)?
            ])
            .db()?;
        let target = Target {
            remote_id,
            header: self.header,
        };
        jobs::add_action(conn, account, &target, self.action)?;
        prune(conn, account, &target.remote_id)
    }
}

/// Repeats a write that was cut off. A Message or a Folder that is gone since then does not stop
/// the others.
fn rewrite(store: &mut dyn Store, account: AccountId, mut edits: Vec<Edit>) -> Result<()> {
    let ids: Vec<String> = edits.iter().map(|e| e.remote_id.clone()).collect();
    let stored: HashSet<String> = store
        .existing_remote_ids(account, &ids)?
        .into_iter()
        .collect();
    edits.retain(|e| stored.contains(&e.remote_id));
    match store.apply_edits(account, &edits) {
        Err(Error::NotFound(_)) => {}
        done => return done,
    }
    for edit in edits {
        match store.apply_edits(account, &[edit]) {
            Ok(()) | Err(Error::NotFound(_)) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

impl Intent {
    pub fn new(meta: &MessageMeta, action: Action, projection: Projection) -> Self {
        Self {
            projection,
            after_send: false,
            submit: Some(Submit {
                header: meta.message_id.clone(),
                action,
                flags: meta.flags,
                folders: meta.folders.clone(),
            }),
        }
    }

    /// A change of the flags of a Message that has this `state` now.
    pub fn flags(
        action: Action,
        to: Flags,
        header: Option<String>,
        state: (Flags, Vec<FolderId>),
    ) -> Self {
        Self {
            projection: Projection::Flags(to),
            after_send: false,
            submit: Some(Submit {
                header,
                action,
                flags: state.0,
                folders: state.1,
            }),
        }
    }

    pub fn after_send(mut self) -> Self {
        self.after_send = true;
        self
    }

    /// Adds it to the journal. Returns the id of its row.
    pub fn prepare(&self, conn: &Connection, account: AccountId, remote: &str) -> Result<i64> {
        conn.prepare_cached("INSERT INTO action_edits (account, remote_id, edit) VALUES (?, ?, ?)")
            .db()?
            .insert(params![account.0, remote, json(self)?])
            .db()
    }
}

/// A row of the journal.
struct Row {
    id: i64,
    remote: String,
    intent: Intent,
}

impl Row {
    /// What it changes of the Message, when it does not give it a new identity.
    fn edit(&self) -> Option<Edit> {
        let (flags, folders) = match &self.intent.projection {
            Projection::Flags(flags) => (Some(*flags), None),
            Projection::Folders(folders) => (None, Some(folders.clone())),
            Projection::Moved(_) => return None,
        };
        Some(Edit {
            remote_id: self.remote.clone(),
            flags,
            folders,
        })
    }
}

impl Queue {
    /// [`Self::edit_all`] for one Message.
    pub fn edit(
        &mut self,
        store: &mut dyn Store,
        meta: &MessageMeta,
        action: Action,
        projection: Projection,
    ) -> Result<()> {
        let intent = Intent::new(meta, action, projection);
        let edits = vec![(meta.remote_id.clone(), intent)];
        let (_, refused) = self.edit_all(store, BTreeMap::from([(meta.account, edits)]))?;
        refused.map_or(Ok(()), Err)
    }

    /// Changes many Messages, the ones of each Account in one write of the store. When the store
    /// refuses an Account, its earlier jobs stay as they were, the Accounts before it keep their
    /// change, and the ones after it do not change. Returns the Accounts that changed, and the
    /// refusal.
    pub fn edit_all(
        &mut self,
        store: &mut dyn Store,
        edits: BTreeMap<AccountId, Vec<(String, Intent)>>,
    ) -> Result<(Vec<AccountId>, Option<Error>)> {
        self.recover_edit(store)?;
        if edits.is_empty() {
            return Ok((Vec::new(), None));
        }
        let tx = self.conn.transaction().db()?;
        let mut journal = Vec::new();
        for (account, edits) in edits {
            let mut rows = Vec::new();
            for (remote, intent) in edits {
                let id = intent.prepare(&tx, account, &remote)?;
                rows.push(Row { id, remote, intent });
            }
            journal.push((account, rows));
        }
        tx.commit().db()?;
        self.edit_pending = true;

        let mut refused = None;
        let mut written = 0;
        for (account, rows) in &journal {
            let edits: Vec<Edit> = rows.iter().filter_map(Row::edit).collect();
            if let Err(error) = store.apply_edits(*account, &edits) {
                refused = Some(error);
                break;
            }
            written += 1;
        }
        let dropped = journal.split_off(written);
        let accounts = journal.iter().map(|(account, _)| *account).collect();
        self.publish(journal, &dropped)?;
        self.edit_pending = false;
        Ok((accounts, refused))
    }

    /// Finishes the changes that were cut off. Returns the Accounts whose mail changed.
    pub fn recover_edit(&mut self, store: &mut dyn Store) -> Result<Vec<AccountId>> {
        if !self.edit_pending {
            return Ok(Vec::new());
        }
        let mut changed = Vec::new();
        let mut journal = Vec::new();
        for (account, rows) in self.journal()? {
            let mut edits = Vec::new();
            let mut finished = Vec::new();
            for row in rows {
                match (&row.intent.projection, row.edit()) {
                    (Projection::Moved(moved), _) => {
                        write_move(store, account, &row.remote, moved)?;
                        self.finish_move(account, row)?;
                        changed.push(account);
                    }
                    (_, Some(edit)) if row.intent.after_send => {
                        // SMTP has committed the reply. The answered job must reach the provider
                        // even when the local flag write fails. A restart retries only this job.
                        match rewrite(store, account, vec![edit]) {
                            Ok(()) => changed.push(account),
                            Err(error) => {
                                log::warn!("account {}: answered flag: {error}", account.0)
                            }
                        }
                        finished.push(row);
                    }
                    (_, edit) => {
                        edits.extend(edit);
                        finished.push(row);
                    }
                }
            }
            if !edits.is_empty() {
                rewrite(store, account, edits)?;
                changed.push(account);
            }
            journal.push((account, finished));
        }
        self.publish(journal, &[])?;
        self.edit_pending = false;
        changed.sort_unstable();
        changed.dedup();
        Ok(changed)
    }

    /// The open rows, in their order for each Account.
    fn journal(&self) -> Result<BTreeMap<AccountId, Vec<Row>>> {
        let mut journal: BTreeMap<AccountId, Vec<Row>> = BTreeMap::new();
        let mut stmt = self
            .conn
            .prepare_cached("SELECT id, account, remote_id, edit FROM action_edits ORDER BY id")
            .db()?;
        let mut rows = stmt.query([]).db()?;
        while let Some(r) = rows.next().db()? {
            let row = Row {
                id: r.get(0).db()?,
                remote: r.get(2).db()?,
                intent: parse(&r.get::<_, String>(3).db()?)?,
            };
            let account = AccountId(r.get(1).db()?);
            journal.entry(account).or_default().push(row);
        }
        Ok(journal)
    }

    /// Moves the jobs of the Message to its new identity, or holds them. Clears the row too.
    fn finish_move(&mut self, account: AccountId, row: Row) -> Result<()> {
        match row.intent.projection {
            Projection::Moved(AfterMove::Rename { new, .. }) => {
                self.rename(account, &row.remote, &new)
            }
            Projection::Moved(AfterMove::Hold { header, folder }) => {
                self.hold(account, &row.remote, header.as_deref(), folder)
            }
            _ => self.publish(vec![(account, vec![row])], &[]),
        }
    }

    /// Adds the jobs of rows that the store has, and clears these rows and the `dropped` ones, in
    /// one transaction.
    fn publish(
        &mut self,
        written: Vec<(AccountId, Vec<Row>)>,
        dropped: &[(AccountId, Vec<Row>)],
    ) -> Result<()> {
        let tx = self.conn.transaction().db()?;
        let clear = |row: &Row| {
            tx.prepare_cached("DELETE FROM action_edits WHERE id = ?")
                .db()?
                .execute([row.id])
                .db()
        };
        for row in dropped.iter().flat_map(|(_, rows)| rows) {
            clear(row)?;
        }
        for (account, rows) in written {
            for row in rows {
                clear(&row)?;
                if let Some(submit) = row.intent.submit {
                    submit.add(&tx, account, row.remote)?;
                }
            }
        }
        tx.commit().db()
    }

    pub fn rechecks(&self, account: AccountId) -> Result<Vec<String>> {
        self.conn
            .prepare_cached("SELECT DISTINCT remote_id FROM action_reconcile WHERE account = ?")
            .db()?
            .query_map([account.0], |r| r.get(0))
            .db()?
            .collect::<rusqlite::Result<_>>()
            .db()
    }

    /// Those of these Messages that [`Self::rechecks`] has.
    pub fn rechecks_of(
        &self,
        account: AccountId,
        remotes: &[impl Serialize],
    ) -> Result<HashSet<String>> {
        self.conn
            .prepare_cached(
                "SELECT DISTINCT remote_id FROM action_reconcile
                 WHERE account = ? AND remote_id IN (SELECT value FROM json_each(?))",
            )
            .db()?
            .query_map(params![account.0, json(&remotes)?], |r| r.get(0))
            .db()?
            .collect::<rusqlite::Result<_>>()
            .db()
    }

    pub fn observed(&self, account: AccountId, remote: &str, kind: Option<&str>) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM action_reconcile WHERE account = ?1 AND remote_id = ?2
            AND (?3 IS NULL OR kind = ?3)",
                params![account.0, remote, kind],
            )
            .db()?;
        prune(&self.conn, account, remote)
    }

    /// Whether [`Self::start_reconciliation`] starts a full sync, unless a recheck answers first.
    pub fn needs_reconciliation(&self, account: AccountId) -> Result<bool> {
        self.conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM action_reconcile
            WHERE account = ? AND scanned = 0)",
                [account.0],
                |r| r.get(0),
            )
            .db()
    }

    /// A provider may have lost the old UID. Reconcile its normal window once and keep
    /// the exact ID until a trustworthy update also covers older cached mail.
    pub fn start_reconciliation(&mut self, account: AccountId) -> Result<()> {
        if self.needs_reconciliation(account)? {
            self.begin_full_sync(account)?;
            self.conn
                .execute(
                    "UPDATE action_reconcile SET scanned = 1 WHERE account = ?",
                    [account.0],
                )
                .db()?;
        }
        Ok(())
    }

    /// Keep the unmodified provider values underneath the optimistic overlay.
    pub fn observe_flags(&self, account: AccountId, remote: &str, flags: Flags) -> Result<()> {
        self.conn
            .execute(
                "UPDATE action_bases SET flags = ? WHERE account = ? AND remote_id = ?",
                params![json(&flags)?, account.0, remote],
            )
            .db()?;
        Ok(())
    }

    pub fn observe_folders(
        &self,
        account: AccountId,
        remote: &str,
        folders: &[FolderId],
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE action_bases SET folders = ? WHERE account = ? AND remote_id = ?",
                params![json(&folders)?, account.0, remote],
            )
            .db()?;
        Ok(())
    }

    /// The server's Folders under the waiting changes of a Message. `None`: no change waits,
    /// or the base has no Folders.
    pub fn base_folders(&self, account: AccountId, remote: &str) -> Result<Option<Vec<FolderId>>> {
        let folders: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT folders FROM action_bases WHERE account = ? AND remote_id = ?",
                params![account.0, remote],
                |r| r.get(0),
            )
            .optional()
            .db()?;
        folders.flatten().map(|f| parse(&f)).transpose()
    }

    /// On success advance the base by this job. On failure remove this job and journal
    /// the recalculated local value before writing it to the store. Returns whether a sync has
    /// to ask the server for the Message ([`Self::rechecks`]).
    pub fn settle_action(
        &mut self,
        store: &mut dyn Store,
        account: AccountId,
        job: &Queued,
        resolution: Resolution,
    ) -> Result<bool> {
        let Job::Apply(action) = &job.job else {
            self.finish_job(job.id)?;
            return Ok(false);
        };
        let remote = match action {
            Action::SetFlags { remote_id, .. }
            | Action::Move { remote_id, .. }
            | Action::Trash { remote_id } => remote_id,
            Action::Delete { remote_id } => {
                let (ask, _) = self.settle_delete(store, account, job, remote_id, resolution)?;
                return Ok(ask);
            }
        };
        let tx = self.conn.transaction().db()?;
        tx.execute("DELETE FROM actions WHERE id = ?", [job.id])
            .db()?;
        let accepted = matches!(resolution, Resolution::Accepted(_));
        let others = if accepted {
            vec![action.clone()]
        } else {
            jobs::message_actions(&tx, account, &[remote])?
        };
        let base: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT flags, folders FROM action_bases WHERE account = ? AND remote_id = ?",
                params![account.0, remote],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .db()?;
        let (flags, folders) = base.unwrap_or_default();
        let projection = match action {
            Action::SetFlags { .. } => flags
                .map(|v| Result::Ok(Projection::Flags(delta::flags_after(parse(&v)?, &others))))
                .transpose()?,
            _ => match &folders {
                None => None,
                Some(v) => {
                    let places = Places::new(&store.folders(account)?);
                    let base = places.known(parse(v)?);
                    Some(Projection::Folders(delta::folders_after(
                        base, &others, &places,
                    )))
                }
            },
        };
        let mut reconcile = !accepted && projection.is_none();
        if accepted {
            match projection {
                Some(Projection::Flags(flags)) => {
                    tx.execute(
                        "UPDATE action_bases SET flags = ? WHERE account = ? AND remote_id = ?",
                        params![json(&flags)?, account.0, remote],
                    )
                    .db()?;
                }
                Some(Projection::Folders(after)) => {
                    let after = json(&after)?;
                    // A copy in a shared folder stays, but the store shows the Message only in
                    // the Trash. A sync that saw this copy before the answer does not name it
                    // again, so ask for it. The server knows the id: that needs no full sync.
                    if matches!(action, Action::Trash { .. })
                        && matches!(resolution, Resolution::Accepted(None))
                        && folders.as_ref() != Some(&after)
                        && keeps_copies(store, account)?
                    {
                        reconcile = true;
                        tx.execute(
                            "INSERT OR IGNORE INTO action_reconcile(account,remote_id,kind,scanned)
                             VALUES (?, ?, 'folders', 1)",
                            params![account.0, remote],
                        )
                        .db()?;
                    }
                    tx.execute(
                        "UPDATE action_bases SET folders = ? WHERE account = ? AND remote_id = ?",
                        params![after, account.0, remote],
                    )
                    .db()?;
                }
                Some(Projection::Moved(_)) => unreachable!("only message state was projected"),
                None => {}
            }
        } else if let Some(projection) = projection {
            Intent {
                projection,
                submit: None,
                after_send: false,
            }
            .prepare(&tx, account, remote)?;
        } else {
            let kind = if matches!(action, Action::SetFlags { .. }) {
                "flags"
            } else {
                "folders"
            };
            tx.execute(
                "INSERT OR IGNORE INTO action_reconcile(account,remote_id,kind) VALUES (?, ?, ?)",
                params![account.0, remote, kind],
            )
            .db()?;
        }
        let remaps = matches!(resolution, Resolution::Accepted(Some(_)));
        if let Resolution::Accepted(Some(mut effect)) = resolution {
            if let AfterMove::Rename { new, target } = &mut effect
                && let Some((flags, folders)) = store.message_state(account, new)?
            {
                let new = new.as_str();
                // A folder read may have inserted the returned UID before COPYUID arrived.
                // Its provider state survives deduplication. Put edits for either UID on top.
                tx.execute(
                    "INSERT OR IGNORE INTO action_bases VALUES (?, ?, ?, ?)",
                    params![account.0, new, json(&flags)?, json(&folders)?],
                )
                .db()?;
                let (known_flags, known_folders): (Option<String>, Option<String>) = tx
                    .query_row(
                        "SELECT flags, folders FROM action_bases WHERE account=? AND remote_id=?",
                        params![account.0, new],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .db()?;
                let pending = jobs::message_actions(&tx, account, &[remote, new])?;
                if !pending.is_empty() {
                    let base_flags = known_flags
                        .as_deref()
                        .map(parse)
                        .transpose()?
                        .unwrap_or(flags);
                    let base_folders = known_folders
                        .as_deref()
                        .map(parse)
                        .transpose()?
                        .unwrap_or(folders);
                    let places = Places::new(&store.folders(account)?);
                    *target = Some((
                        delta::flags_after(base_flags, &pending),
                        delta::folders_after(base_folders, &pending, &places),
                    ));
                }
            }
            Intent {
                projection: Projection::Moved(effect),
                submit: None,
                after_send: false,
            }
            .prepare(&tx, account, remote)?;
        }
        prune(&tx, account, remote)?;
        tx.commit().db()?;
        if !accepted || remaps {
            self.edit_pending = true;
            self.recover_edit(store)?;
        }
        Ok(reconcile)
    }
}

/// Whether a delete can leave copies of a Message in other Folders. Over IMAP without labels each
/// Folder has its own copy, and the ones that are not the person's own stay.
pub(crate) fn keeps_copies(store: &dyn Store, account: AccountId) -> Result<bool> {
    let record = crate::local::account(store, account)?;
    Ok(!record.semantics.no_folder && matches!(record.mail.backend, MailBackend::Imap(_)))
}

/// Takes the Message's rows out of the journal: the caller finished them in this transaction.
pub fn clear(conn: &Connection, account: AccountId, remote: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM action_edits WHERE account = ? AND remote_id = ?",
        params![account.0, remote],
    )
    .db()
    .map(drop)
}

pub fn prune(conn: &Connection, account: AccountId, remote: &str) -> Result<()> {
    conn.prepare_cached(
        "DELETE FROM action_bases WHERE account = ?1 AND remote_id = ?2
        AND NOT EXISTS (SELECT 1 FROM actions WHERE account = ?1 AND remote_id = ?2)
        AND NOT EXISTS (SELECT 1 FROM action_reconcile WHERE account = ?1 AND remote_id = ?2)",
    )
    .db()?
    .execute(params![account.0, remote])
    .db()?;
    Ok(())
}

/// Held/renamed jobs now describe the new remote ID. Existing server observations for
/// the new ID take precedence if sync already observed that copy separately.
pub fn rename_base(conn: &Connection, account: AccountId, old: &str, new: &str) -> Result<()> {
    if old == new {
        return Ok(());
    }
    conn.execute(
        "INSERT OR IGNORE INTO action_reconcile SELECT account, ?3, kind, scanned FROM
        action_reconcile WHERE account=?1 AND remote_id=?2",
        params![account.0, old, new],
    )
    .db()?;
    conn.execute(
        "DELETE FROM action_reconcile WHERE account=? AND remote_id=?",
        params![account.0, old],
    )
    .db()?;
    conn.execute(
        "INSERT OR IGNORE INTO action_bases
        SELECT account, ?3, flags, folders FROM action_bases WHERE account=?1 AND remote_id=?2",
        params![account.0, old, new],
    )
    .db()?;
    conn.execute(
        "DELETE FROM action_bases WHERE account=? AND remote_id=?",
        params![account.0, old],
    )
    .db()?;
    Ok(())
}
