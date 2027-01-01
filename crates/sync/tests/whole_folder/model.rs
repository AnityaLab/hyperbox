//! Changes of whole folders, single changes, Undo, new mail, syncs and restarts in a random order.
//! After each step this computer, and at the end the server too, are as a simple model says.

use hyperbox_core::contract::model::FlagChanges;

use super::*;

const EMAILS: u32 = 40;
const STEPS: u32 = 50;

/// What one change of a folder did, for its Undo: the state of each email before it.
struct Done {
    changed: FolderChanged,
    change: FolderChange,
    before: Mail,
}

struct Model {
    kind: Kind,
    travel: FolderId,
    /// The labels of an email in Gmail's trash are here too.
    mail: Mail,
}

impl Model {
    fn shown(&self) -> Mail {
        let mail = self.mail.iter();
        mail.map(|(n, s)| (*n, seen_as(s.clone()))).collect()
    }

    /// The change of one email that is in `from`. `false`: it has none.
    fn change(&mut self, n: u32, from: &str, change: FolderChange) -> bool {
        let (travel, trash) = (self.kind.travel(), self.kind.trash());
        let labels = self.kind == Kind::Gmail;
        let old = self.mail[&n].clone();
        let (folders, seen, starred) = self.mail.get_mut(&n).unwrap();
        let mut go = |from: &str, to: Option<&str>| {
            if folders.remove(from) {
                folders.extend(to.map(str::to_owned));
            }
        };
        match change {
            FolderChange::Read => *seen = true,
            FolderChange::Unread => *seen = false,
            FolderChange::Star => *starred = true,
            FolderChange::Unstar => *starred = false,
            FolderChange::Move(to) => {
                assert_eq!(to, self.travel);
                go(from, Some(travel));
            }
            FolderChange::Archive => go("INBOX", (!labels).then_some("Archive")),
            FolderChange::Trash if labels => {
                folders.remove("INBOX");
                folders.insert(trash.into());
            }
            FolderChange::Trash => *folders = BTreeSet::from([trash.into()]),
            FolderChange::DeleteForever => drop(self.mail.remove(&n)),
        }
        self.mail.get(&n) != Some(&old)
    }

    /// Whether the person sees the email in this folder.
    fn is_in(&self, n: u32, folder: &str) -> bool {
        (self.mail.get(&n)).is_some_and(|s| seen_as(s.clone()).0.contains(folder))
    }

    fn undo(&mut self, done: &Done) -> usize {
        let (travel, trash) = (self.kind.travel(), self.kind.trash());
        let labels = self.kind == Kind::Gmail;
        let mut changed = 0;
        for (n, (was, _, _)) in &done.before {
            let deleted = self.is_in(*n, trash);
            let Some((folders, seen, starred)) = self.mail.get_mut(n) else {
                continue;
            };
            let old = (folders.clone(), *seen, *starred);
            // Back from `got`, if the email is still there.
            let mut back = |got: &str| {
                if folders.contains(got) && !deleted {
                    if !was.contains(got) {
                        folders.remove(got);
                    }
                    folders.extend(was.iter().cloned());
                }
            };
            match done.change {
                FolderChange::Read => *seen = false,
                FolderChange::Unread => *seen = true,
                FolderChange::Star => *starred = false,
                FolderChange::Unstar => *starred = true,
                FolderChange::Move(_) => back(travel),
                FolderChange::Archive if labels => {
                    if !deleted {
                        folders.insert("INBOX".into());
                    }
                }
                FolderChange::Archive => back("Archive"),
                FolderChange::Trash => {
                    if deleted {
                        folders.remove(trash);
                        folders.extend(was.iter().cloned());
                    }
                }
                FolderChange::DeleteForever => unreachable!("it has no Undo"),
            }
            changed += usize::from((folders.clone(), *seen, *starred) != old);
        }
        changed
    }
}

fn some_mail(rng: &mut fastrand::Rng, kind: Kind, n: u32) -> Page {
    let flags = Flags {
        seen: rng.bool(),
        starred: rng.bool(),
        ..Flags::default()
    };
    let places = match (rng.u32(..4), kind) {
        (0, Kind::Gmail | Kind::Fastmail) => vec!["INBOX", kind.travel()],
        (1, _) => vec![kind.travel()],
        _ => vec!["INBOX"],
    };
    mail(n, &places, flags)
}

/// The same change of one email that is here.
async fn change_one(world: &World, n: u32, change: FolderChange) -> bool {
    let account = world.account;
    let found = world.engine.read(move |s| {
        let ids = s.remote_ids(account)?;
        for thread in s.threads_for_remote(account, &ids)? {
            for (m, _) in s.thread(thread)? {
                if number(m.message_id.as_ref().unwrap()) == n {
                    return Ok(Some((thread, m.id)));
                }
            }
        }
        Ok(None)
    });
    let Some((thread, message)) = found.await.unwrap() else {
        return false;
    };
    let engine = &world.engine;
    let flags = |seen, starred| FlagChanges {
        seen,
        starred,
        answered: None,
    };
    let changed = match change {
        FolderChange::Read => engine.set_flags(message, flags(Some(true), None)).await,
        FolderChange::Star => engine.set_flags(message, flags(None, Some(true))).await,
        FolderChange::Archive => engine.archive(thread).await,
        FolderChange::Trash => engine.trash(thread).await,
        _ => unreachable!(),
    };
    changed.unwrap();
    true
}

async fn run(kind: Kind, seed: u64) {
    let mut rng = fastrand::Rng::with_seed(seed);
    let (here, others): (Vec<_>, Vec<_>) = (1..=EMAILS)
        .map(|n| (n, some_mail(&mut rng, kind, n)))
        .partition(|(n, _)| *n <= EMAILS / 4);
    let page = |(_, page)| page;
    let here = here.into_iter().map(page).collect();
    let mut world = World::new(kind, here, others.into_iter().map(page).collect()).await;
    world.fake.script().apply_delay = Some(Duration::from_millis(300));
    world.fake.script().answer_delay = Some(Duration::from_millis(300));
    let mut model = Model {
        kind,
        travel: world.folder(kind.travel()).await,
        mail: world.server(),
    };
    let mut done: Vec<Done> = Vec::new();
    let mut steps: Vec<String> = Vec::new();
    let mut last = EMAILS;
    let mut stopped = false;
    for _ in 0..STEPS {
        let step = match rng.u32(..20) {
            0..8 => {
                let folder = *rng.choice(&["INBOX", kind.travel(), kind.trash()]).unwrap();
                let change = *rng
                    .choice(&[
                        FolderChange::Read,
                        FolderChange::Unread,
                        FolderChange::Star,
                        FolderChange::Unstar,
                        FolderChange::Move(model.travel),
                        FolderChange::Archive,
                        FolderChange::Trash,
                        FolderChange::DeleteForever,
                    ])
                    .unwrap();
                let bad = match change {
                    // The labels of an email in Gmail's trash are not known here.
                    FolderChange::Move(_) => {
                        folder == kind.travel() || (folder == "TRASH" && kind == Kind::Gmail)
                    }
                    FolderChange::Trash => folder == kind.trash(),
                    FolderChange::DeleteForever => folder != kind.trash(),
                    _ => false,
                };
                if bad {
                    continue;
                }
                let unread_only = rng.u32(..4) == 0;
                // While an email waits to leave Gmail's trash, no list says which labels it has.
                // And a trash takes the place of a move that waits, so its Undo does not know
                // the labels that the move alters.
                if kind == Kind::Gmail && world.rows("actions WHERE job LIKE '%Move%'") > 0 {
                    world.settle().await;
                }
                let before = model.mail.clone();
                let id = world.folder(folder).await;
                let engine = &world.engine;
                let changed = engine.change_folder(world.account, id, unread_only, change);
                let changed = changed.await.unwrap();
                let there = before
                    .iter()
                    .filter(|(n, s)| model.is_in(**n, folder) && !(unread_only && s.1));
                let there: Vec<u32> = there.map(|(n, _)| *n).collect();
                let mut was = before.clone();
                was.retain(|n, _| there.contains(n) && model.change(*n, folder, change));
                let step = format!("{change:?} of {folder}, unread only: {unread_only}");
                let (got, want) = (changed.emails, was.len());
                // A move whose answer was lost counts two times: the server has the new id already.
                let right = got == want || (stopped && kind == Kind::Imap && got > want);
                assert!(
                    right,
                    "{kind:?} {seed} {steps:#?} {step}: {got}, not {want}"
                );
                if changed.undo.is_some() {
                    done.push(Done {
                        changed,
                        change,
                        before: was,
                    });
                }
                step
            }
            8..11 if !done.is_empty() => {
                let done = done.swap_remove(rng.usize(..done.len()));
                let step = format!("undo {:?} of {:?}", done.change, done.before.keys());
                let changed = world.undo(done.changed).await;
                let wanted = model.undo(&done);
                // One that is not here and has it already gets a change that does nothing.
                assert!(changed >= wanted, "{kind:?} {seed} {steps:#?} {step}");
                step
            }
            11..13 => {
                let n = rng.u32(1..=last);
                let change = *rng
                    .choice(&[
                        FolderChange::Read,
                        FolderChange::Star,
                        FolderChange::Archive,
                        FolderChange::Trash,
                    ])
                    .unwrap();
                if kind == Kind::Gmail && change == FolderChange::Trash {
                    world.settle().await;
                }
                if model.is_in(n, "INBOX") && change_one(&world, n, change).await {
                    model.change(n, "INBOX", change);
                }
                format!("{change:?} of email {n}")
            }
            13 => {
                last += 1;
                let new = some_mail(&mut rng, kind, last);
                world.fake.seed(std::slice::from_ref(&new));
                model.mail.insert(last, world.server()[&last].clone());
                format!("new mail {last}")
            }
            14 => {
                world.sync(|m| number_of(&m.raw).is_multiple_of(3)).await;
                "a page".into()
            }
            15 => {
                world.sync_all().await;
                "a full sync".into()
            }
            16 => {
                done.clear();
                stopped = true;
                world.restart().await;
                run_for(1).await;
                "restart".into()
            }
            17 => {
                done.clear();
                stopped = true;
                world.kill().await;
                run_for(1).await;
                "kill".into()
            }
            _ => {
                let wait = rng.u64(..3000);
                tokio::time::sleep(Duration::from_millis(wait)).await;
                format!("wait {wait} ms")
            }
        };
        steps.push(step);
        // The answer to a move was lost with the process: the next sync finds the new id, and
        // the change of the Message under it shows then.
        if world.rows("actions WHERE state = 'held'") > 0 {
            continue;
        }
        // The answer to a move was lost with the process: the next sync finds the new id, and
        // the change of the Message under it shows then.
        if world.rows("actions WHERE state = 'held'") > 0 {
            continue;
        }
        // The answer to a move was lost with the process: the next sync finds the new id, and
        // the change of the Message under it shows then.
        if world.rows("actions WHERE state = 'held'") > 0 {
            continue;
        }
        let mut want = model.shown();
        let stored = world.stored().await;
        want.retain(|n, _| stored.contains_key(n));
        assert_same(&stored, &want, &format!("{kind:?} {seed} {steps:#?}: here"));
    }
    world.settle().await;
    let what = format!("{kind:?} {seed} {steps:#?}");
    world.assert_all(&model.shown(), &what).await;
}

#[tokio::test(start_paused = true)]
async fn any_order_of_changes_ends_as_the_model_says() {
    for kind in KINDS {
        for seed in 0..12 {
            run(kind, seed).await;
        }
    }
}
