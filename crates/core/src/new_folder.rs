//! The part of [`create_folder`](crate::contract::source::MailSource::create_folder) and of
//! [`rename_folder`](crate::contract::source::MailSource::rename_folder) that is the same for each
//! provider: never a second Folder with the name, also when the answer of the server is lost.

use crate::contract::source::RemoteFolder;
use crate::contract::{Error, Result};

/// The refusal of a name that a Folder has already.
pub const EXISTS: &str = "A folder with this name exists already.";

/// Looks for the Folder, makes it, and looks again when the answer does not say that it is there.
/// `list` reads the Folders from the server, `is_it` knows the new one among them, and `make` gets
/// the list from before.
pub async fn create_once<L, Listed, M, Made>(
    parent: Option<&str>,
    list: L,
    is_it: impl Fn(&RemoteFolder) -> bool,
    make: M,
) -> Result<RemoteFolder>
where
    L: Fn() -> Listed,
    Listed: Future<Output = Result<Vec<RemoteFolder>>>,
    M: FnOnce(Vec<RemoteFolder>) -> Made,
    Made: Future<Output = Result<RemoteFolder>>,
{
    let folders = list().await?;
    if folders.iter().any(&is_it) {
        return Err(Error::Rejected(EXISTS.into()));
    }
    if let Some(parent) = parent {
        let Some(parent) = folders.iter().find(|f| f.remote_id == parent) else {
            return Err(Error::NotFound(
                "The server does not have the folder around it.".into(),
            ));
        };
        if !parent.rights.add_folder {
            return Err(Error::Rejected(
                "This folder cannot have folders inside.".into(),
            ));
        }
    }
    let refusal = match make(folders).await {
        Err(e) if !matches!(e, Error::Auth(_)) => e,
        answer => return answer,
    };
    // The server can have made it and then lost the connection. A client that sent the request
    // again by itself gets a refusal because of its own first one.
    let found = match list().await {
        Ok(folders) => folders.into_iter().find(is_it),
        Err(_) => None,
    };
    found.ok_or(refusal)
}

/// The Folder `id` of `folders`, when it can have the name `name` in its place.
pub fn renamable<'a>(
    folders: &'a [RemoteFolder],
    id: &str,
    name: &str,
) -> Result<&'a RemoteFolder> {
    let Some(target) = folders.iter().find(|f| f.remote_id == id) else {
        return Err(Error::NotFound(
            "The server does not have this folder.".into(),
        ));
    };
    if target.role.is_some() || !target.rights.rename {
        return Err(Error::Rejected("This folder keeps its name.".into()));
    }
    let near = |f: &&RemoteFolder| f.parent == target.parent && f.remote_id != id;
    if folders.iter().filter(near).any(|f| same(&f.name, name)) {
        return Err(Error::Rejected(EXISTS.into()));
    }
    Ok(target)
}

/// People do not see two names that differ only in the case as two.
pub fn same(one: &str, two: &str) -> bool {
    one.to_lowercase() == two.to_lowercase()
}

/// [`rename_folder`](crate::contract::source::MailSource::rename_folder) for a provider that does
/// it in one request: checks the list, sends, and looks again when the answer is an error.
pub async fn rename_once<L, Listed, Sent>(
    id: &str,
    name: &str,
    list: L,
    send: impl FnOnce() -> Sent,
) -> Result<RemoteFolder>
where
    L: Fn() -> Listed,
    Listed: Future<Output = Result<Vec<RemoteFolder>>>,
    Sent: Future<Output = Result<()>>,
{
    let folders = list().await?;
    let target = renamable(&folders, id, name)?;
    let renamed = RemoteFolder {
        name: name.to_owned(),
        ..target.clone()
    };
    if target.name == name {
        return Ok(renamed);
    }
    let refusal = match send().await {
        Ok(()) => return Ok(renamed),
        Err(e @ Error::Auth(_)) => return Err(e),
        Err(e) => e,
    };
    // The server can have done it and then lost the connection.
    let done = |f: &RemoteFolder| f.remote_id == id && f.name == name;
    match list().await {
        Ok(folders) if folders.iter().any(done) => Ok(renamed),
        _ => Err(refusal),
    }
}

/// A name with the character that the server puts between the levels of a path.
pub fn separator(sign: &str) -> Error {
    Error::Rejected(format!("This server does not allow “{sign}” in a name."))
}

/// A provider whose refusals have only a status or a code: everything in the request but the name
/// is the same each time, so the name is the reason.
pub fn refused_name(refusal: Error) -> Error {
    match refusal {
        Error::Rejected(message) => {
            log::warn!("the name of a folder: {message}");
            Error::Rejected("The server does not allow this name.".into())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::source::FolderRights;
    use std::cell::RefCell;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    /// Nothing here waits.
    fn now<T>(future: impl Future<Output = T>) -> T {
        match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
            Poll::Ready(value) => value,
            Poll::Pending => panic!("the future waits"),
        }
    }

    /// Makes "Acme" in `parent` on a server with `before`. `made` says if the server made it, and
    /// `answer` is what it said.
    fn create(
        before: Vec<RemoteFolder>,
        parent: Option<&str>,
        made: bool,
        answer: Result<()>,
    ) -> (Result<RemoteFolder>, usize) {
        let server = RefCell::new(before);
        let acme = || RemoteFolder {
            parent: parent.map(String::from),
            ..RemoteFolder::new("acme", "Acme", None)
        };
        let result = now(create_once(
            parent,
            async || Ok(server.borrow().clone()),
            |f| f.name == "Acme" && f.parent.as_deref() == parent,
            async |_| {
                if made {
                    server.borrow_mut().push(acme());
                }
                answer.map(|()| acme())
            },
        ));
        let folders = server.into_inner();
        let count = folders.iter().filter(|f| f.name == "Acme").count();
        (result, count)
    }

    #[test]
    fn a_folder_that_is_there_is_never_made_again() {
        let there = vec![RemoteFolder::new("1", "Acme", None)];
        let (result, count) = create(there.clone(), None, true, Ok(()));
        assert!(matches!(result, Err(Error::Rejected(_))));
        assert_eq!(count, 1);
        // The same name in another place is another folder.
        let inside = [there, vec![RemoteFolder::new("2", "Clients", None)]].concat();
        let (result, count) = create(inside, Some("2"), true, Ok(()));
        assert_eq!(result.unwrap().parent.as_deref(), Some("2"));
        assert_eq!(count, 2);
    }

    #[test]
    fn a_lost_answer_gives_the_folder_that_the_server_made() {
        let lost = || Err(Error::Offline("cut off".into()));
        let (result, count) = create(Vec::new(), None, true, lost());
        assert_eq!(result.unwrap().remote_id, "acme");
        assert_eq!(count, 1);
        let (result, count) = create(Vec::new(), None, false, lost());
        assert!(matches!(result, Err(Error::Offline(_))));
        assert_eq!(count, 0);
    }

    #[test]
    fn the_folder_around_it_must_be_there_and_allow_it() {
        let (result, count) = create(Vec::new(), Some("gone"), true, Ok(()));
        assert!(matches!(result, Err(Error::NotFound(_))));
        assert_eq!(count, 0);
        let closed = RemoteFolder {
            rights: FolderRights {
                add_folder: false,
                ..FolderRights::all()
            },
            ..RemoteFolder::new("1", "Team", None)
        };
        let (result, count) = create(vec![closed], Some("1"), true, Ok(()));
        assert!(matches!(result, Err(Error::Rejected(_))));
        assert_eq!(count, 0);
    }

    /// Renames "Acme" (the id `1`) on a server that has also "Beta" and an Inbox. `done` says if
    /// the server did it, and `answer` is what it said. Also how many requests it got.
    fn rename(name: &str, done: bool, answer: Result<()>) -> (Result<RemoteFolder>, usize) {
        let inbox = RemoteFolder::new(
            "3",
            "Inbox",
            Some(crate::contract::model::FolderRole::Inbox),
        );
        let server = RefCell::new(vec![
            RemoteFolder::new("1", "Acme", None),
            RemoteFolder::new("2", "Beta", None),
            inbox,
        ]);
        let asked = RefCell::new(0);
        let result = now(rename_once(
            "1",
            name,
            async || Ok(server.borrow().clone()),
            async || {
                *asked.borrow_mut() += 1;
                if done {
                    server.borrow_mut()[0].name = name.to_owned();
                }
                answer
            },
        ));
        (result, asked.into_inner())
    }

    #[test]
    fn a_rename_checks_the_list_before_the_request() {
        for name in ["Beta", "BETA", "inbox"] {
            let (result, asked) = rename(name, true, Ok(()));
            assert!(matches!(&result, Err(Error::Rejected(e)) if e == EXISTS));
            assert_eq!(asked, 0, "{name}");
        }
        // The same name needs nothing, and only other capitals are a new name.
        assert_eq!(rename("Acme", true, Ok(())).1, 0);
        let (result, asked) = rename("ACME", true, Ok(()));
        assert_eq!((result.unwrap().name.as_str(), asked), ("ACME", 1));
    }

    #[test]
    fn a_lost_answer_to_a_rename_looks_at_the_folder() {
        let lost = || Err(Error::Offline("cut off".into()));
        let (result, asked) = rename("Gamma", true, lost());
        assert_eq!((result.unwrap().name.as_str(), asked), ("Gamma", 1));
        let (result, asked) = rename("Gamma", false, lost());
        assert!(matches!(result, Err(Error::Offline(_))));
        assert_eq!(asked, 1);
    }

    #[test]
    fn a_folder_that_keeps_its_name_or_is_gone_is_refused() {
        let inbox = RemoteFolder::new(
            "3",
            "Inbox",
            Some(crate::contract::model::FolderRole::Inbox),
        );
        let mut closed = RemoteFolder::new("4", "Closed", None);
        closed.rights.rename = false;
        let folders = [inbox, closed];
        for id in ["3", "4"] {
            assert!(matches!(
                renamable(&folders, id, "New"),
                Err(Error::Rejected(_))
            ));
        }
        assert!(matches!(
            renamable(&folders, "5", "New"),
            Err(Error::NotFound(_))
        ));
    }
}
