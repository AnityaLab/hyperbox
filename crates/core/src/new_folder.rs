//! The part of [`create_folder`](crate::contract::source::MailSource::create_folder) that is the
//! same for each provider: never a second Folder with the name, also when the answer of the
//! server is lost.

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

/// A name with the character that the server puts between the levels of a path.
pub fn separator(sign: &str) -> Error {
    Error::Rejected(format!("This server does not allow “{sign}” in a name."))
}

/// A provider whose refusals have only a status or a code: everything in the request but the name
/// is the same each time, so the name is the reason.
pub fn refused_name(refusal: Error) -> Error {
    match refusal {
        Error::Rejected(message) => {
            log::warn!("new folder: {message}");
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
}
