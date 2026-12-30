//! The mail actions on a Thread, without Qt: the UI's bridge objects and the agents' tools both
//! call these, so an action takes one path (the store first, then the sync engine's queue; offline
//! it waits in the queue). Each returns the steps that undo exactly what it changed.

use hyperbox_core::contract::model::{FlagChanges, FolderId, FolderRole, MessageId, ThreadId};
use hyperbox_core::contract::{Error, Result};
use hyperbox_sync::{Engine, Moved};
use serde::{Deserialize, Serialize};

/// One step that undoes an action. A list of them runs newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Undo {
    /// Each Message's flags as they were.
    Flags {
        messages: Vec<(i64, bool, bool)>,
    },
    Archive {
        thread: i64,
    },
    Unarchive {
        thread: i64,
    },
    /// The Folders that the Thread's Messages got or lost.
    Folders {
        thread: i64,
        add: Vec<i64>,
        remove: Vec<i64>,
    },
    /// Out of the Folder `to`: each Message that moved, with the Folders it left and got.
    Moved {
        to: i64,
        messages: Vec<(i64, Vec<i64>, Vec<i64>)>,
    },
    /// Out of the trash: each Message with the Folders it was in.
    Restore {
        messages: Vec<(i64, Vec<i64>)>,
    },
}

/// Stars the newest Message, or unstars every starred Message of the Thread.
pub async fn set_starred(engine: &Engine, thread: ThreadId, starred: bool) -> Result<Vec<Undo>> {
    let messages = engine.read(move |store| store.thread(thread)).await?;
    let targets: Vec<_> = if starred {
        messages.last().map(|(m, _)| m).into_iter().collect()
    } else {
        messages
            .iter()
            .map(|(m, _)| m)
            .filter(|m| m.flags.starred)
            .collect()
    };
    let before: Vec<(i64, bool, bool)> = targets
        .iter()
        .filter(|m| m.flags.starred != starred)
        .map(|m| (m.id.0, m.flags.seen, m.flags.starred))
        .collect();
    for (id, _, _) in &before {
        let changes = FlagChanges {
            starred: Some(starred),
            ..FlagChanges::default()
        };
        engine.set_flags(MessageId(*id), changes).await?;
    }
    Ok(flags_undo(before))
}

/// Unread: the newest Message; read: every Message of the Thread.
pub async fn set_unread(engine: &Engine, thread: ThreadId, unread: bool) -> Result<Vec<Undo>> {
    let messages = engine.read(move |store| store.thread(thread)).await?;
    let targets: Vec<_> = if unread {
        messages.last().map(|(m, _)| m).into_iter().collect()
    } else {
        messages
            .iter()
            .map(|(m, _)| m)
            .filter(|m| !m.flags.seen)
            .collect()
    };
    let before: Vec<(i64, bool, bool)> = targets
        .iter()
        .filter(|m| m.flags.seen == unread)
        .map(|m| (m.id.0, m.flags.seen, m.flags.starred))
        .collect();
    for (id, _, _) in &before {
        let changes = FlagChanges {
            seen: Some(!unread),
            ..FlagChanges::default()
        };
        engine.set_flags(MessageId(*id), changes).await?;
    }
    Ok(flags_undo(before))
}

fn flags_undo(before: Vec<(i64, bool, bool)>) -> Vec<Undo> {
    if before.is_empty() {
        Vec::new()
    } else {
        vec![Undo::Flags { messages: before }]
    }
}

pub async fn archive(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    engine.archive(thread).await?;
    Ok(vec![Undo::Unarchive { thread: thread.0 }])
}

pub async fn unarchive(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    engine.unarchive(thread).await?;
    Ok(vec![Undo::Archive { thread: thread.0 }])
}

/// Moves the Thread to the Folder `to`, out of `from`. Without `from` the engine finds what each
/// Message leaves. No step when nothing changed.
pub async fn move_thread(
    engine: &Engine,
    thread: ThreadId,
    to: FolderId,
    from: Option<FolderId>,
) -> Result<Vec<Undo>> {
    let ids = |folders: Vec<FolderId>| folders.into_iter().map(|f| f.0).collect();
    let messages: Vec<_> = engine
        .move_thread(thread, to, from)
        .await?
        .into_iter()
        .map(|m| (m.message.0, ids(m.left), ids(m.got)))
        .collect();
    Ok(if messages.is_empty() {
        Vec::new()
    } else {
        vec![Undo::Moved { to: to.0, messages }]
    })
}

/// What [`move_threads`] did: the Threads that changed, in the order of the moves, the steps that
/// undo them all, and the first error.
#[derive(Debug, Default)]
pub struct MovedThreads {
    pub threads: Vec<ThreadId>,
    pub undo: Vec<Undo>,
    pub error: Option<Error>,
}

/// [`move_thread`] for each: one that cannot move does not stop the next ones.
pub async fn move_threads(
    engine: &Engine,
    moves: Vec<(ThreadId, FolderId, Option<FolderId>)>,
) -> MovedThreads {
    let mut done = MovedThreads::default();
    for (thread, to, from) in moves {
        match move_thread(engine, thread, to, from).await {
            Ok(undo) if undo.is_empty() => {}
            Ok(undo) => {
                done.threads.push(thread);
                done.undo.extend(undo);
            }
            Err(e) => done.error = done.error.or(Some(e)),
        }
    }
    done
}

/// Adds the Folders `add` to the Thread's Messages and takes `remove` away. The undo gives each
/// back only where the move changed it.
pub async fn move_to(
    engine: &Engine,
    thread: ThreadId,
    add: Vec<FolderId>,
    remove: Vec<FolderId>,
) -> Result<Vec<Undo>> {
    let before = folders_of(engine, thread).await?;
    let added: Vec<i64> = add
        .iter()
        .filter(|f| !before.iter().all(|m| m.contains(f)))
        .map(|f| f.0)
        .collect();
    let removed: Vec<i64> = remove
        .iter()
        .filter(|f| before.iter().any(|m| m.contains(f)))
        .map(|f| f.0)
        .collect();
    engine.move_to(thread, add, remove).await?;
    Ok(vec![Undo::Folders {
        thread: thread.0,
        add: removed,
        remove: added,
    }])
}

/// To the trash; the undo puts each Message back in the Folders it was in. A Message that was in
/// the trash before stays there.
pub async fn trash(engine: &Engine, thread: ThreadId) -> Result<Vec<Undo>> {
    let messages = engine
        .read(move |store| {
            let messages = store.thread(thread)?;
            let Some((first, _)) = messages.first() else {
                return Err(Error::NotFound("This thread is gone.".into()));
            };
            let trash = store
                .folders(first.account)?
                .into_iter()
                .find(|f| f.role == Some(FolderRole::Trash))
                .map(|f| f.id);
            Ok(messages
                .into_iter()
                .filter(|(m, _)| trash.is_none_or(|t| !m.folders.contains(&t)))
                .map(|(m, _)| (m.id.0, m.folders.iter().map(|f| f.0).collect()))
                .collect::<Vec<_>>())
        })
        .await?;
    engine.trash(thread).await?;
    Ok(if messages.is_empty() {
        Vec::new()
    } else {
        vec![Undo::Restore { messages }]
    })
}

/// Runs undo steps, newest first; stops at the first error.
pub async fn undo(engine: &Engine, steps: Vec<Undo>) -> Result<()> {
    for step in steps.into_iter().rev() {
        match step {
            Undo::Flags { messages } => {
                for (id, seen, starred) in messages {
                    let changes = FlagChanges {
                        seen: Some(seen),
                        starred: Some(starred),
                        ..FlagChanges::default()
                    };
                    engine.set_flags(MessageId(id), changes).await?;
                }
            }
            Undo::Archive { thread } => engine.archive(ThreadId(thread)).await?,
            Undo::Unarchive { thread } => engine.unarchive(ThreadId(thread)).await?,
            Undo::Folders {
                thread,
                add,
                remove,
            } => {
                engine
                    .move_to(
                        ThreadId(thread),
                        add.into_iter().map(FolderId).collect(),
                        remove.into_iter().map(FolderId).collect(),
                    )
                    .await?
            }
            Undo::Moved { to, messages } => {
                let ids = |folders: Vec<i64>| folders.into_iter().map(FolderId).collect();
                let messages = messages
                    .into_iter()
                    .map(|(id, left, got)| Moved {
                        message: MessageId(id),
                        left: ids(left),
                        got: ids(got),
                    })
                    .collect();
                engine.move_back(FolderId(to), messages).await?;
            }
            Undo::Restore { messages } => {
                let messages = messages
                    .into_iter()
                    .map(|(id, folders)| {
                        let folders = folders.into_iter().map(FolderId).collect();
                        (MessageId(id), folders)
                    })
                    .collect();
                engine.restore(messages).await?;
            }
        }
    }
    Ok(())
}

/// [`undo`] for the steps of one action on many Threads: a step that fails does not stop the
/// others. The first error comes back at the end.
pub async fn undo_each(engine: &Engine, steps: Vec<Undo>) -> Result<()> {
    let mut result = Ok(());
    for step in steps.into_iter().rev() {
        result = result.and(undo(engine, vec![step]).await);
    }
    result
}

/// Each Message's Folders.
async fn folders_of(engine: &Engine, thread: ThreadId) -> Result<Vec<Vec<FolderId>>> {
    engine
        .read(move |store| {
            Ok(store
                .thread(thread)?
                .into_iter()
                .map(|(m, _)| m.folders)
                .collect())
        })
        .await
}

#[cfg(test)]
mod tests {
    use hyperbox_conformance::engine::*;
    use hyperbox_conformance::mail::*;
    use hyperbox_core::contract::model::{Account, Flags};

    use super::*;

    /// One Thread with a Message in each of `mail`.
    async fn thread(account: Account, mail: &[&[&str]]) -> (Setup, ThreadId) {
        let fake = Fake::new(imap_folders());
        let messages = (1..).zip(mail);
        let messages = messages.map(|(n, folders)| new(n, folders, Flags::default(), Some("t")));
        fake.page(messages.collect(), "c1", false);
        let t = setup(account, fake).await;
        t.start();
        run_for(1).await;
        let (thread, _) = t.find_remote("m1").await;
        (t, thread)
    }

    async fn sorted_folders(engine: &Engine, thread: ThreadId) -> Vec<Vec<FolderId>> {
        let mut messages = folders_of(engine, thread).await.unwrap();
        messages.iter_mut().for_each(|folders| folders.sort());
        messages
    }

    /// The steps are saved as text between a change and its undo.
    fn saved(steps: Vec<Undo>) -> Vec<Undo> {
        serde_json::from_str(&serde_json::to_string(&steps).unwrap()).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_saved_move_gives_each_message_its_own_folders_back() {
        for account in [imap_account(), gmail_account()] {
            let mail: [&[&str]; 3] = [&["INBOX"], &["Archive"], &["Sent"]];
            let (t, thread) = thread(account, &mail).await;
            let travel = t.folder_id("Travel").await;
            let before = sorted_folders(&t.engine, thread).await;

            let steps = move_thread(&t.engine, thread, travel, None).await.unwrap();
            assert_ne!(sorted_folders(&t.engine, thread).await, before);
            undo(&t.engine, saved(steps)).await.unwrap();
            assert_eq!(sorted_folders(&t.engine, thread).await, before);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_move_that_changes_nothing_has_no_step() {
        let (t, thread) = thread(imap_account(), &[&["Travel"]]).await;
        let travel = t.folder_id("Travel").await;
        let steps = move_thread(&t.engine, thread, travel, None).await.unwrap();
        assert_eq!(steps, []);
    }

    #[tokio::test(start_paused = true)]
    async fn a_thread_that_cannot_move_does_not_stop_the_next_ones() {
        let (t, thread) = thread(imap_account(), &[&["INBOX"]]).await;
        let travel = t.folder_id("Travel").await;
        let moves = vec![
            (ThreadId(99), travel, None),
            (thread, FolderId(99), None),
            (thread, travel, None),
            // It is in Travel now.
            (thread, travel, None),
        ];
        let moved = move_threads(&t.engine, moves).await;
        assert_eq!(moved.threads, [thread]);
        assert_eq!(moved.undo.len(), 1);
        let error = moved.error;
        assert!(matches!(error, Some(Error::NotFound(_))), "{error:?}");
    }

    /// A move of an older version saved the Folders of the whole Thread.
    #[tokio::test(start_paused = true)]
    async fn a_step_that_an_older_version_saved_still_runs() {
        let (t, thread) = thread(gmail_account(), &[&["Travel"]]).await;
        let (inbox, travel) = (t.folder_id("INBOX").await, t.folder_id("Travel").await);
        let (id, add, remove) = (thread.0, inbox.0, travel.0);
        let step =
            format!(r#"[{{"op":"folders","thread":{id},"add":[{add}],"remove":[{remove}]}}]"#);
        let steps = serde_json::from_str(&step).unwrap();
        undo(&t.engine, steps).await.unwrap();
        assert_eq!(sorted_folders(&t.engine, thread).await, [[inbox]]);
    }
}
