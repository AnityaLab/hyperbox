//! The available thread actions and their targets. Reading a context menu never opens its thread.

use std::collections::HashSet;

use hyperbox_core::archive;
use hyperbox_core::contract::model::{
    Account, ArchiveMode, Folder, FolderId, FolderRole, MailBackend, MessageBody, MessageId,
    MessageMeta, ThreadId,
};
use hyperbox_core::contract::store::Store;
use hyperbox_core::contract::{Error, Result};
use hyperbox_core::folder_path::Paths;
use serde_json::{Value, json};

use crate::{compose, mailbox, view};

const DESTINATIONS: &[(FolderRole, &str)] = &[
    (FolderRole::Inbox, "inbox"),
    (FolderRole::Sent, "sent"),
    (FolderRole::Drafts, "drafts"),
    (FolderRole::Archive, "archive"),
    (FolderRole::Spam, "spam"),
    (FolderRole::Trash, "trash"),
];

/// Sort key and QML role for a folder the user can move a thread to.
fn destination(folder: &Folder, account: &Account) -> Option<(usize, &'static str)> {
    if !folder.rights.add_mail {
        return None;
    }
    match folder.role {
        Some(role) => DESTINATIONS
            .iter()
            .enumerate()
            .find(|(_, (r, _))| *r == role)
            .map(|(order, (_, key))| (order, *key)),
        // Gmail assigns its categories; over IMAP, a `CATEGORY_` name is a mailbox someone made.
        None if account.mail.backend == MailBackend::GmailRest
            && folder.remote_id.starts_with("CATEGORY_") =>
        {
            None
        }
        None => Some((DESTINATIONS.len(), "")),
    }
}

pub fn context(store: &dyn Store, id: ThreadId, accounts: &[Account]) -> Result<Value> {
    let messages = match store.thread(id) {
        Err(Error::NotFound(_)) => return Ok(Value::Null),
        result => result?,
    };
    let Some((latest, _)) = messages.last() else {
        return Ok(Value::Null);
    };
    let Some(account) = accounts.iter().find(|a| a.id == latest.account) else {
        return Ok(Value::Null);
    };
    let folders = store.folders(account.id)?;
    let current: HashSet<_> = messages
        .iter()
        .flat_map(|(m, _)| m.folders.iter().copied())
        .collect();
    let role_id = |role| {
        folders
            .iter()
            .find(|f| f.role == Some(role))
            .map_or(-1, |f| f.id.0)
    };
    let in_role = |role| current.contains(&FolderId(role_id(role)));
    // A new reply to a deleted thread joins the messages in the Trash: the thread can be deleted
    // again while one of its messages is outside Trash and Spam.
    let gone = [role_id(FolderRole::Trash), role_id(FolderRole::Spam)].map(FolderId);
    let can_delete = messages
        .iter()
        .any(|(m, _)| !m.folders.iter().any(|f| gone.contains(f)));
    let paths = Paths::new(&folders);
    let mut destinations: Vec<_> = folders
        .iter()
        .filter_map(|f| destination(f, account).map(|(order, key)| (order, key, paths.of(f), f.id)))
        .collect();
    destinations.sort_by_cached_key(|(order, _, path, _)| (*order, path.to_lowercase()));
    let choices: Vec<_> = destinations
        .into_iter()
        .map(|(_, key, path, id)| {
            json!({
                "id": id, "name": path, "role": key, "current": current.contains(&id)
            })
        })
        .collect();
    let own = compose::sender::own_addresses(accounts);
    let own: Vec<_> = own.iter().map(String::as_str).collect();
    let sender = messages
        .iter()
        .rev()
        .map(|(m, _)| &m.from)
        .find(|a| !own.iter().any(|e| e.eq_ignore_ascii_case(&a.email)));
    // Archive is off without a Folder to move to; `archiveGone`: the one the person chose left
    // the server, so the tooltip says to choose another.
    let target = archive::target(&account.settings, &folders);
    let labels = account.semantics.archive == ArchiveMode::RemoveInbox;
    let archive = labels || target.folder().is_some();
    let archive_gone = !labels && target == archive::Target::ChosenGone;
    // The one that this Account's Archive mailbox lists.
    let archive_id = mailbox::archive_folder(account, &folders).map_or(-1, |f| f.id.0);
    Ok(json!({
        "accountId": account.id, "accountName": account.name, "accountTone": account.tone,
        "newest": latest.id, "subject": latest.subject,
        "fromName": sender.map(view::display_name).unwrap_or_default(),
        "fromAddress": sender.map_or("", |a| a.email.as_str()), "canReplyAll": compose::can_reply_all(latest, &own),
        "canReplyList": compose::list_address(latest, &own).is_some(),
        "starred": messages.iter().any(|(m, _)| m.flags.starred), "unread": messages.iter().any(|(m, _)| !m.flags.seen),
        "inInbox": in_role(FolderRole::Inbox), "inTrash": in_role(FolderRole::Trash), "inSpam": in_role(FolderRole::Spam),
        "canArchive": archive, "archiveGone": archive_gone, "canDelete": can_delete, "inboxId": role_id(FolderRole::Inbox), "trashId": role_id(FolderRole::Trash),
        "spamId": role_id(FolderRole::Spam), "archiveId": archive_id, "folders": choices
    }))
}

/// The seen messages at and after the chosen message in the thread's reading order.
pub fn unread_targets(
    messages: &[(MessageMeta, MessageBody)],
    start: MessageId,
) -> Result<Vec<MessageId>> {
    let index = messages
        .iter()
        .position(|(m, _)| m.id == start)
        .ok_or_else(|| Error::NotFound("This message is no longer in this thread.".into()))?;
    Ok(messages[index..]
        .iter()
        .filter(|(m, _)| m.flags.seen)
        .map(|(m, _)| m.id)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperbox_core::contract::model::AccountId;
    use hyperbox_core::contract::source::{FolderRights, RemoteFolder};
    use hyperbox_store::SqliteStore;

    #[test]
    fn moves_offer_custom_mailboxes_and_skip_a_folder_that_takes_no_mail() {
        let account = Account {
            id: AccountId(1),
            ..crate::service::google_account("test@example.com".into(), "Work".into(), 1)
        };
        let mut folder = Folder {
            id: FolderId(1),
            account: account.id,
            name: "Personal".into(),
            remote_id: "CATEGORY_Personal".into(),
            role: None,
            parent: None,
            holds_mail: true,
            hidden: false,
            order: None,
            rights: FolderRights::all(),
        };
        for role in [None, Some(FolderRole::Sent), Some(FolderRole::Drafts)] {
            folder.role = role;
            folder.rights.add_mail = true;
            assert!(destination(&folder, &account).is_some(), "{role:?}");
            folder.rights.add_mail = false;
            assert!(destination(&folder, &account).is_none(), "{role:?}");
        }
    }

    #[test]
    fn a_thread_can_be_deleted_until_all_its_messages_are_in_trash_or_spam() {
        let mut store = SqliteStore::in_memory().unwrap();
        let mut account = crate::service::gmail_api_account("me@example.com", "Work", 2);
        account.id = store.add_account(&account).unwrap();
        let remote = |id: &str, role| RemoteFolder::new(id, id, Some(role));
        let folders = store
            .set_folders(
                account.id,
                &[
                    remote("INBOX", FolderRole::Inbox),
                    remote("TRASH", FolderRole::Trash),
                    remote("SPAM", FolderRole::Spam),
                ],
            )
            .unwrap();
        let id = |role| folders.iter().find(|f| f.role == Some(role)).unwrap().id;
        let (inbox, trash, spam) = (
            id(FolderRole::Inbox),
            id(FolderRole::Trash),
            id(FolderRole::Spam),
        );
        let (mut meta, body) = hyperbox_mime::parse(
            b"From: a@example.com\r\nTo: me@example.com\r\nSubject: Plans\r\n\r\nMail",
            account.id,
            "a",
            Some(1),
        )
        .unwrap();
        for (n, (folders, expected)) in [
            (vec![vec![inbox]], true),
            (vec![vec![trash], vec![inbox]], true),
            (vec![vec![spam], vec![inbox]], true),
            (vec![vec![trash], vec![]], true),
            (vec![vec![trash], vec![trash]], false),
            (vec![vec![trash], vec![spam]], false),
        ]
        .into_iter()
        .enumerate()
        {
            meta.provider_thread = Some(format!("thread{n}"));
            let mut last = None;
            for (i, message) in folders.iter().enumerate() {
                meta.remote_id = format!("{n}-{i}");
                meta.folders = message.clone();
                last = Some(store.upsert_message(&meta, &body).unwrap());
            }
            let (thread, _, _) = store.message(last.unwrap()).unwrap();
            assert_eq!(store.thread(thread).unwrap().len(), folders.len());
            let menu = context(&store, thread, std::slice::from_ref(&account)).unwrap();
            assert_eq!(menu["canDelete"], expected, "{folders:?}");
        }
    }

    #[test]
    fn the_archive_id_is_the_folder_that_the_archive_mailbox_lists() {
        let folder = |id: &str, role| RemoteFolder::new(id, id, role);
        for (role, chosen, listed) in [
            (Some(FolderRole::Archive), None, Some("Archive")),
            (Some(FolderRole::Archive), Some("Done"), Some("Done")),
            // Without the role the mailbox lists the mail outside the others, whatever the name.
            (None, None, None),
        ] {
            let mut store = SqliteStore::in_memory().unwrap();
            let mut account =
                crate::service::google_account("me@example.com".into(), "Work".into(), 1);
            let choice = chosen.map(|id: &str| archive::Choice {
                id: id.into(),
                name: id.into(),
            });
            account.settings = archive::with_choice(&account.settings, choice.as_ref());
            account.id = store.add_account(&account).unwrap();
            let folders = store
                .set_folders(account.id, &[folder("Archive", role), folder("Done", None)])
                .unwrap();
            let (meta, body) = hyperbox_mime::parse(
                b"From: a@example.com\r\nTo: me@example.com\r\nSubject: Plans\r\n\r\nMail",
                account.id,
                "a",
                Some(1),
            )
            .unwrap();
            let message = store.upsert_message(&meta, &body).unwrap();
            let (thread, _, _) = store.message(message).unwrap();
            let menu = context(&store, thread, &[account]).unwrap();
            let id = listed.map_or(-1, |name| {
                folders.iter().find(|f| f.name == name).unwrap().id.0
            });
            assert_eq!(menu["archiveId"], id, "{listed:?}");
        }
    }

    #[test]
    fn menus_use_the_target_thread_and_leave_its_read_state_alone() {
        let mut store = SqliteStore::in_memory().unwrap();
        let mut account = crate::service::gmail_api_account("me@example.com", "Work", 2);
        account.id = store.add_account(&account).unwrap();
        let remote = |id: &str, name: &str, role| RemoteFolder::new(id, name, role);
        let no_mail = |mut folder: RemoteFolder| {
            folder.rights.add_mail = false;
            folder
        };
        let year = RemoteFolder {
            parent: Some("Label_1".into()),
            ..remote("Label_2", "2026", None)
        };
        let folders = store
            .set_folders(
                account.id,
                &[
                    remote("INBOX", "Inbox", Some(FolderRole::Inbox)),
                    year,
                    remote("Label_1", "Travel", None),
                    remote("Label_3", "Bills", None),
                    remote("CATEGORY_SOCIAL", "Social", None),
                    no_mail(remote("SENT", "Sent", Some(FolderRole::Sent))),
                    no_mail(remote("DRAFT", "Drafts", Some(FolderRole::Drafts))),
                ],
            )
            .unwrap();
        let id = |name: &str| folders.iter().find(|f| f.name == name).unwrap().id;
        let (inbox, travel) = (id("Inbox"), id("Travel"));
        let (mut meta, body) = hyperbox_mime::parse(b"From: Alice <a@example.com>\r\nTo: me@example.com, b@example.com\r\nSubject: Plans\r\n\r\nMail", account.id, "a", Some(1)).unwrap();
        meta.folders = vec![inbox];
        meta.provider_thread = Some("thread1".into());
        let first = store.upsert_message(&meta, &body).unwrap();
        meta.from.email = account.address.clone();
        meta.to[0].email = "a@example.com".into();
        meta.remote_id = "b".into();
        meta.date = 2;
        meta.flags.seen = true;
        meta.flags.starred = true;
        let last = store.upsert_message(&meta, &body).unwrap();
        let (thread, _, _) = store.message(last).unwrap();
        let before = store.thread(thread).unwrap();

        let menu = context(&store, thread, std::slice::from_ref(&account)).unwrap();
        assert_eq!(menu["newest"], last.0);
        assert_eq!(menu["fromAddress"], "a@example.com");
        assert_eq!(menu["unread"], true);
        assert_eq!(menu["starred"], true);
        assert_eq!(
            menu["canReplyAll"], false,
            "both recipients are already in To"
        );
        assert_eq!(menu["canReplyList"], false);
        assert_eq!(
            menu["folders"],
            json!([
                {"id": inbox, "name":"Inbox","role":"inbox","current":true},
                {"id": id("Bills"), "name":"Bills","role":"","current":false},
                {"id": travel, "name":"Travel","role":"","current":false},
                {"id": id("2026"), "name":"Travel/2026","role":"","current":false}
            ])
        );
        assert_eq!(unread_targets(&before, first).unwrap(), [last]);
        assert!(unread_targets(&before, MessageId(-1)).is_err());
        assert_eq!(
            context(&store, ThreadId(-1), &[account]).unwrap(),
            Value::Null
        );
        assert_eq!(store.thread(thread).unwrap(), before);
    }
}
