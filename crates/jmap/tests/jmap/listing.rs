//! `folder_ids` on JMAP: the shared cases, and a server that gives no total.

use std::ops::Range;
use std::sync::Arc;

use hyperbox_conformance::jmap::{FakeJmap, JmapState, email, mailbox};
use hyperbox_conformance::listing::{ListFixture, Place, Refusal};
use hyperbox_core::contract::Error;
use hyperbox_core::contract::source::MailSource;
use serde_json::json;

struct Fixture(FakeJmap);

async fn build() -> Fixture {
    let fake = FakeJmap::start().await;
    (fake.state().mailboxes).push(mailbox("mb-named", "Ärger / Reise", None));
    Fixture(fake)
}

hyperbox_conformance::listing::suite!(build);

fn id(place: Place) -> &'static str {
    match place {
        Place::Inbox => "mb-inbox",
        Place::Trash => "mb-trash",
        Place::Spam => "mb-junk",
        Place::Named => "mb-named",
        Place::Absent => "mb-gone",
    }
}

fn put(state: &mut JmapState, mailbox: &str, n: usize, unread: bool) -> String {
    let id = format!("m{n}");
    let received = jiff::Timestamp::from_second(1_796_000_000 + n as i64).unwrap();
    let mut email = email(&id, mailbox, &received.to_string());
    if !unread {
        email["keywords"] = json!({ "$seen": true });
    }
    state.add_email(email);
    id
}

impl ListFixture for Fixture {
    const REQUESTS: usize = 1;
    const PAGES: usize = 3;

    fn source(&self) -> Arc<dyn MailSource> {
        Arc::new(super::client(&self.0))
    }

    fn folder(&self, place: Place) -> String {
        id(place).into()
    }

    fn add(&self, place: Place, numbers: Range<usize>, unread: bool) -> Vec<String> {
        let mut state = self.0.state();
        numbers
            .map(|n| put(&mut state, id(place), n, unread))
            .collect()
    }

    fn small_pages(&self) {
        self.0.state().max_query = Some(500);
    }

    fn refuse(&self, refusal: Option<(usize, Refusal)>) {
        let mut state = self.0.state();
        match refusal {
            Some((page, refusal)) => state.lists.refuse(page, refusal),
            None => state.lists = Default::default(),
        }
    }

    fn change_after(&self, page: usize, leaves: &str, comes: usize) {
        let leaves = leaves.to_owned();
        self.0.state().lists.change_after(page, move |state| {
            state.emails.retain(|e| e["id"] != *leaves);
            put(state, "mb-inbox", comes, true);
        });
    }

    fn requests(&self) -> usize {
        std::mem::take(&mut self.0.state().requests).len()
    }
}

/// The last email of every page goes away, so no page can go on from it.
#[tokio::test]
async fn a_list_that_never_stays_is_an_error() {
    fn last_goes(state: &mut JmapState) {
        let last = state.emails.len() - 2;
        state.emails.remove(last);
        state.lists.change_after(1, last_goes);
    }
    let fixture = build().await;
    fixture.add(Place::Inbox, 0..20, true);
    fixture.0.state().max_query = Some(2);
    fixture.0.state().lists.change_after(1, last_goes);
    let list = fixture.source().folder_ids("mb-inbox", false).await;
    assert!(matches!(list, Err(Error::Server { .. })), "{list:?}");
}

/// A server that stops in the middle does not end the list.
#[tokio::test]
async fn an_empty_page_before_the_total_is_no_end() {
    let fixture = build().await;
    fixture.add(Place::Inbox, 0..5, true);
    fixture.0.state().max_query = Some(0);
    let list = fixture.source().folder_ids("mb-inbox", false).await;
    assert!(matches!(list, Err(Error::Server { .. })), "{list:?}");
}
