//! What a person can do with an own Folder of an Account. This is the one place that says it: the
//! menu in the sidebar and the command palette show what [`commands`] gives, in its order, and
//! nothing for a Folder without a command.

use hyperbox_core::contract::model::FolderId;
use serde::Serialize;

use crate::mailbox::{self, Parent, Row};

/// A command on a Folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Command {
    /// `hide` or `show`; `FolderCommands.qml` has the words and the icon.
    pub id: &'static str,
    /// The Folders that the command changes. The undo of the command changes the same ones.
    pub folders: Vec<FolderId>,
}

/// The commands for the row at `at`. `hides`: the provider can hide a Folder.
///
/// A hidden Folder is out of the list with the Folders inside it, and a shown one can be reached:
/// "hide" takes all those inside that still show, and "show" brings the ones inside and the
/// hidden ones around it. A Folder without mail has no state of its own, so it is never a part.
pub fn commands(rows: &[Row], at: usize, hides: bool) -> Vec<Command> {
    let row = &rows[at];
    if !hides || row.folder.is_none_or(mailbox::is_category) {
        return Vec::new();
    }
    let block = at..=at + mailbox::inside(rows, at).len();
    let mut parts: Vec<&Row> = block.map(|i| &rows[i]).collect();
    if row.hidden {
        let mut above = row.parent;
        while let Some(Parent::Folder(id)) = above {
            let parent = rows[..at]
                .iter()
                .rfind(|r| r.folder.is_some_and(|f| f.id == id));
            above = parent.and_then(|r| r.parent);
            parts.extend(parent);
        }
    }
    let folders: Vec<_> = parts
        .into_iter()
        .filter_map(|r| r.folder)
        .filter(|f| f.holds_mail && f.hidden == row.hidden)
        .map(|f| f.id)
        .collect();
    if folders.is_empty() {
        return Vec::new();
    }
    let id = if row.hidden { "show" } else { "hide" };
    vec![Command { id, folders }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperbox_core::contract::model::{AccountId, Folder, FolderRole};
    use hyperbox_core::contract::source::FolderRights;

    fn folder(id: i64, parent: Option<i64>, name: &str) -> Folder {
        Folder {
            id: FolderId(id),
            account: AccountId(1),
            remote_id: name.into(),
            name: name.into(),
            role: None,
            parent: parent.map(FolderId),
            holds_mail: true,
            hidden: false,
            order: None,
            rights: FolderRights::all(),
        }
    }

    /// Work (1) with Clients (2) with Acme (3) and Zen (4), then Receipts (5) by itself.
    fn folders(hidden: &[i64], without_mail: &[i64]) -> Vec<Folder> {
        let mut folders = vec![
            folder(1, None, "Work"),
            folder(2, Some(1), "Clients"),
            folder(3, Some(2), "Acme"),
            folder(4, Some(2), "Zen"),
            folder(5, None, "Receipts"),
        ];
        for f in &mut folders {
            f.hidden = hidden.contains(&f.id.0);
            f.holds_mail = !without_mail.contains(&f.id.0);
        }
        folders
    }

    fn of(folders: &[Folder], id: i64, hides: bool) -> Option<(&'static str, Vec<i64>)> {
        let rows = mailbox::rows(folders);
        let is = |r: &Row| r.folder.is_some_and(|f| f.id.0 == id);
        let mut commands = commands(&rows, rows.iter().position(is).unwrap(), hides);
        assert!(commands.len() < 2);
        let command = commands.pop()?;
        let mut ids: Vec<i64> = command.folders.iter().map(|f| f.0).collect();
        ids.sort_unstable();
        Some((command.id, ids))
    }

    #[test]
    fn a_hide_takes_the_folders_inside_that_still_show() {
        assert_eq!(of(&folders(&[], &[]), 5, true), Some(("hide", vec![5])));
        assert_eq!(
            of(&folders(&[], &[]), 2, true),
            Some(("hide", vec![2, 3, 4]))
        );
        assert_eq!(
            of(&folders(&[4], &[]), 1, true),
            Some(("hide", vec![1, 2, 3]))
        );
        // A folder without mail is only the way to the ones inside it.
        assert_eq!(of(&folders(&[], &[2]), 2, true), Some(("hide", vec![3, 4])));
    }

    #[test]
    fn a_show_brings_what_is_inside_and_what_is_around() {
        let all = [1, 2, 3, 4];
        assert_eq!(
            of(&folders(&all, &[]), 3, true),
            Some(("show", vec![1, 2, 3]))
        );
        assert_eq!(
            of(&folders(&all, &[]), 2, true),
            Some(("show", vec![1, 2, 3, 4]))
        );
        assert_eq!(of(&folders(&[3, 4], &[]), 3, true), Some(("show", vec![3])));
        // Clients has no mail and nothing in it shows, so it is hidden too.
        assert_eq!(
            of(&folders(&[3, 4], &[2]), 2, true),
            Some(("show", vec![3, 4]))
        );
    }

    #[test]
    fn no_command_where_nothing_is_possible() {
        assert_eq!(of(&folders(&[], &[]), 5, false), None);
        // Without mail, and nothing inside.
        assert_eq!(of(&folders(&[], &[5]), 5, true), None);
        let mut inbox = folder(1, None, "INBOX");
        inbox.role = Some(FolderRole::Inbox);
        let promotions = Folder {
            remote_id: "CATEGORY_PROMOTIONS".into(),
            ..folder(2, None, "Promotions")
        };
        let folders = [inbox, promotions];
        let rows = mailbox::rows(&folders);
        for at in 0..rows.len() {
            assert_eq!(commands(&rows, at, true), [], "{}", rows[at].label);
        }
    }
}
