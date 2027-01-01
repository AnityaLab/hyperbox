//! The lane of the reads and the lane of the changes (docs/adr/0033): which source has both, what
//! the one does while the other waits for its server, and how they stop.

use std::sync::Arc;
use std::time::Duration;

use hyperbox_conformance::engine::*;
use hyperbox_conformance::lanes::{Lane, Watched};
use hyperbox_conformance::mail::*;
use hyperbox_conformance::store::file_store;
use hyperbox_core::contract::model::{Account, Flags};
use hyperbox_core::contract::query::Query;
use hyperbox_core::contract::session::Session;
use hyperbox_core::contract::source::{Changes, SyncCursor};
use hyperbox_sync::{AccountState, DEFAULT_POLL, DEFAULT_UNDO_WINDOW, Engine};
use tempfile::TempDir;
use tokio::time::Instant;

const HOUR: Duration = Duration::from_secs(3600);

/// The accounts with both lanes.
fn apis() -> [Account; 3] {
    [gmail_account(), outlook_account(), fastmail_account()]
}

/// A started account with the emails 1 to 10, after its first sync.
async fn started(account: Account) -> (Setup, Arc<Watched>) {
    started_in(account, &tempfile::tempdir().unwrap()).await
}

async fn started_in(account: Account, files: &TempDir) -> (Setup, Arc<Watched>) {
    let fake = Fake::new(imap_folders());
    fake.page((1..=10).map(inbox).collect(), "c1", false);
    let store = file_store(files);
    let t = setup_on(account, fake, store).await;
    let asked = Watched::new(t.fake.clone());
    start(&t, asked.clone());
    run_for(5).await;
    assert_eq!(t.threads(Query::default()).await.len(), 10);
    (t, asked)
}

fn start(t: &Setup, mail: Arc<Watched>) {
    let session = Session {
        mail,
        submit: t.fake.clone(),
        calendar: None,
    };
    t.engine.start(t.account, session, DEFAULT_POLL).unwrap();
}

async fn is_here(t: &Setup, row: &str) -> bool {
    let stored = stored(&t.engine, t.account).await;
    stored.iter().any(|s| s == row)
}

/// Once, and not in the Inbox: Gmail has no folder for it.
async fn is_archived(t: &Setup, n: u32) -> bool {
    let stored = stored(&t.engine, t.account).await;
    let of_it = |s: &&String| s.starts_with(&format!("m{n}:"));
    let rows: Vec<_> = stored.iter().filter(of_it).collect();
    rows.len() == 1 && !rows[0].contains("INBOX")
}

/// Every IMAP account, also Gmail's, does one thing at a time: a move gives its email a new id,
/// and a read in the middle of it would show the email two times.
#[tokio::test(start_paused = true)]
async fn only_a_source_with_ids_that_stay_has_two_lanes() {
    let accounts = [imap_account(), google_imap_account()].map(|a| (a, false));
    for (account, two) in accounts.into_iter().chain(apis().map(|a| (a, true))) {
        let (t, asked) = started(account.clone()).await;
        t.fake.script().sync_delay = Some(Duration::from_secs(2));
        t.fake.script().apply_delay = Some(Duration::from_secs(1));
        for n in 1..=10 {
            let (thread, _) = t.find(n).await;
            t.engine.archive(thread).await.unwrap();
            t.engine.wake(t.account);
            tokio::time::sleep(Duration::from_millis(700)).await;
        }
        run_for(60).await;
        assert_eq!(t.fake.script().applied.len(), 10);
        assert_eq!(asked.together() > Duration::ZERO, two, "{account:?}");
        assert_eq!((asked.most(Lane::Read), asked.most(Lane::Change)), (1, 1));
    }
}

/// One change that needs an hour: new mail and an opened folder come meanwhile.
#[tokio::test(start_paused = true)]
async fn reads_do_not_wait_for_a_slow_change() {
    for account in apis() {
        let (t, _) = started(account).await;
        t.fake.script().apply_delay = Some(HOUR);
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;

        t.fake.page(vec![inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(1).await;
        assert!(is_here(&t, "m11: INBOX").await, "new mail");

        t.fake.script().folder_pages.push_back(Ok(Changes {
            changes: vec![new(12, &["Travel"], Flags::default(), None)],
            cursor: SyncCursor("end".into()),
            more: false,
            unopened: Vec::new(),
        }));
        t.engine.select_folder(t.account, Some("Travel".into()));
        let asked = Instant::now();
        let page = t.engine.folder_page(t.account, "Travel".into(), None);
        page.await.unwrap();
        assert!(asked.elapsed() < Duration::from_secs(1));
        assert!(is_here(&t, "m12: Travel").await, "the opened folder");
        assert!(t.fake.script().applied.is_empty(), "the change still waits");
        assert!(is_archived(&t, 1).await);
    }
}

/// One page that needs an hour: a click goes to the server meanwhile, and the page, which is from
/// before it, does not take it back.
#[tokio::test(start_paused = true)]
async fn a_change_does_not_wait_for_a_slow_read_and_the_read_does_not_undo_it() {
    for account in apis() {
        let (t, _) = started(account).await;
        t.fake.script().sync_delay = Some(HOUR);
        t.fake.page(vec![inbox(1), inbox(11)], "c2", false);
        t.engine.wake(t.account);
        run_for(1).await;
        let (thread, _) = t.find(1).await;
        t.engine.archive(thread).await.unwrap();
        run_for(1).await;
        assert_eq!(t.fake.script().applied.len(), 1);
        t.fake.script().sync_delay = None;
        run_for(3600).await;
        assert!(is_here(&t, "m11: INBOX").await, "the page came");
        assert!(is_archived(&t, 1).await);
    }
}

/// The app closes, and the account goes, without a wait for what is at the server. After a start
/// the change goes again.
#[tokio::test(start_paused = true)]
async fn a_stop_does_not_wait_for_either_lane() {
    for account in apis() {
        for remove in [false, true] {
            let files = tempfile::tempdir().unwrap();
            let (mut t, asked) = started_in(account.clone(), &files).await;
            {
                let mut script = t.fake.script();
                script.sync_delay = Some(HOUR);
                script.apply_delay = Some(HOUR);
            }
            let (thread, _) = t.find(1).await;
            t.engine.archive(thread).await.unwrap();
            t.engine.wake(t.account);
            run_for(1).await;
            assert!(asked.together() > Duration::ZERO, "both are at the server");
            let stopped = Instant::now();
            if remove {
                t.engine.remove_account(t.account).await.unwrap();
            } else {
                t.engine.shutdown().await;
            }
            assert!(stopped.elapsed() < Duration::from_secs(1));
            run_for(7200).await;
            assert!(t.fake.script().applied.is_empty());
            if remove {
                assert!(stored(&t.engine, t.account).await.is_empty());
                continue;
            }
            t.fake.script().sync_delay = None;
            t.fake.script().apply_delay = None;
            let queue = t.dir.path().join("queue.sqlite3");
            let engine = Engine::open(file_store(&files), queue, DEFAULT_UNDO_WINDOW).await;
            t.engine = engine.unwrap();
            start(&t, asked);
            run_for(5).await;
            assert_eq!(t.fake.script().applied.len(), 1);
            assert!(is_archived(&t, 1).await);
            let state = t.engine.account_state(t.account);
            assert_eq!(state, Some(AccountState::Idle));
        }
    }
}

/// The list of the folders is from before a hide that the server did meanwhile.
#[tokio::test(start_paused = true)]
async fn a_folder_list_from_before_a_hide_does_not_show_the_folder() {
    for account in [gmail_account(), fastmail_account()] {
        let (t, _) = started(account).await;
        t.fake.script().folders_delay = Some(Duration::from_secs(10));
        t.engine.wake(t.account);
        run_for(2).await;
        let travel = t.folder_id("Travel").await;
        let hidden = t.engine.set_hidden(t.account, vec![travel], true);
        assert_eq!(hidden.await.unwrap(), [travel]);
        run_for(2).await;
        assert_eq!(t.fake.script().hides, [("Travel".into(), true)]);
        for _ in 0..30 {
            let account = t.account;
            let folders = t.engine.read(move |s| s.folders(account)).await.unwrap();
            assert!(folders.iter().find(|f| f.id == travel).unwrap().hidden);
            run_for(1).await;
        }
    }
}
