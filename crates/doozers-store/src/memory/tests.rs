//! `MemoryStore`: the file and its migrations, visibility, the shared-write rule, the limits, and
//! recall.

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::migrate::MEMORY_MIGRATIONS;
use crate::{JournalMode, MEMORY_SCHEMA_VERSION, SCHEMA_VERSION};

const CAP: usize = 2200;

fn at(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap()
}

/// The `doozers.db` of the data root `dir`, which the group owners' instance ids come from.
async fn instances_in(dir: &Path) -> Store {
    Store::open(dir.join("doozers.db")).await.unwrap()
}

async fn open_in(dir: &Path) -> MemoryStore {
    MemoryStore::open(
        dir.join("agents/helper/memory.db"),
        OpenOptions::new(),
        &instances_in(dir).await,
    )
    .await
    .unwrap()
}

async fn open() -> (tempfile::TempDir, MemoryStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = open_in(dir.path()).await;
    (dir, store)
}

fn user_owner(name: &str) -> MemoryOwner {
    MemoryOwner::User(UserId::new(name).unwrap())
}

fn group_owner(instance: &str, conversation: &str) -> MemoryOwner {
    MemoryOwner::Group {
        instance: instance.to_owned(),
        conversation: ConversationId::new(conversation).unwrap(),
    }
}

/// The agent's owner in a DM: may write shared memories.
fn owner() -> MemoryViewer {
    MemoryViewer::new(user_owner("owner"), true)
}

/// A user who isn't the agent's owner.
fn guest(name: &str) -> MemoryViewer {
    MemoryViewer::new(user_owner(name), false)
}

fn group(instance: &str, conversation: &str) -> MemoryViewer {
    MemoryViewer::new(group_owner(instance, conversation), false)
}

/// A config job with no requester.
fn config_job() -> MemoryViewer {
    MemoryViewer::new(MemoryOwner::None, true)
}

fn new(content: &str) -> NewMemory {
    NewMemory {
        content: content.to_owned(),
        core: false,
        shared: false,
        source_session: None,
    }
}

fn new_core(content: &str) -> NewMemory {
    NewMemory {
        core: true,
        ..new(content)
    }
}

fn new_shared(content: &str) -> NewMemory {
    NewMemory {
        shared: true,
        ..new(content)
    }
}

fn new_shared_core(content: &str) -> NewMemory {
    NewMemory {
        core: true,
        shared: true,
        ..new(content)
    }
}

async fn add(store: &MemoryStore, viewer: &MemoryViewer, memory: NewMemory) -> Memory {
    store.add(viewer, memory, CAP, at(1_000)).await.unwrap()
}

fn content_edit(content: &str) -> MemoryEdit {
    MemoryEdit {
        content: Some(content.to_owned()),
        ..MemoryEdit::default()
    }
}

fn overflow(err: Error) -> CoreOverflow {
    match err {
        Error::CoreCapExceeded(overflow) => *overflow,
        other => panic!("expected CoreCapExceeded, got {other:?}"),
    }
}

async fn user_version(store: &Store) -> i64 {
    store
        .read(|conn| Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?))
        .await
        .unwrap()
}

async fn has_table(store: &Store, name: &'static str) -> bool {
    store
        .read(move |conn| {
            Ok(conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |row| row.get::<_, i64>(0),
            )? == 1)
        })
        .await
        .unwrap()
}

/// The ids among `ids` that `viewer` can `get`.
async fn visible_to(store: &MemoryStore, viewer: &MemoryViewer, ids: &[MemoryId]) -> Vec<MemoryId> {
    let mut seen = Vec::new();
    for &id in ids {
        match store.get(viewer, id).await {
            Ok(memory) => {
                assert_eq!(memory.id, id);
                seen.push(id);
            }
            Err(Error::UnknownMemory(unknown)) => assert_eq!(unknown, id),
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }
    seen
}

fn ids(memories: &[Memory]) -> Vec<MemoryId> {
    memories.iter().map(|m| m.id).collect()
}

// --- The file and its migrations ----------------------------------------------------------------

#[tokio::test]
async fn first_open_creates_private_directories_and_file() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_in(dir.path()).await;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(store.path(), dir.path().join("agents/helper/memory.db"));
    assert_eq!(mode(&dir.path().join("agents")), 0o700);
    assert_eq!(mode(&dir.path().join("agents/helper")), 0o700);
    assert_eq!(mode(store.path()), 0o600);

    // A write creates the WAL files, which follow the database's mode.
    add(&store, &owner(), new("remember")).await;
    for suffix in ["-wal", "-shm"] {
        let mut name = store.path().as_os_str().to_owned();
        name.push(suffix);
        assert_eq!(mode(Path::new(&name)), 0o600, "{suffix}");
    }
}

#[tokio::test]
async fn an_existing_file_keeps_its_mode() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.db");
    std::fs::write(&path, b"").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    let instances = instances_in(dir.path()).await;
    MemoryStore::open(&path, OpenOptions::new(), &instances)
        .await
        .unwrap();
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[tokio::test]
async fn reopening_keeps_the_data_and_does_not_migrate_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = open_in(dir.path()).await;
    let memory = add(&store, &owner(), new_core("the cat is called Miso")).await;
    drop(store);

    let ran_hook = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = ran_hook.clone();
    let options = OpenOptions::new().before_migrate(move |_| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    });
    let store = MemoryStore::open(
        dir.path().join("agents/helper/memory.db"),
        options,
        &instances_in(dir.path()).await,
    )
    .await
    .unwrap();
    assert!(!ran_hook.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(store.get(&owner(), memory.id).await.unwrap(), memory);
    assert_eq!(user_version(&store.store).await, MEMORY_SCHEMA_VERSION);
    let found = store.recall(&owner(), "miso", 10).await.unwrap();
    assert_eq!(ids(&found), [memory.id]);
}

#[tokio::test]
async fn the_schema_version_is_independent_from_doozers_db() {
    let dir = tempfile::tempdir().unwrap();
    let doozers = Store::open(dir.path().join("doozers.db")).await.unwrap();
    let store = open_in(dir.path()).await;
    assert_eq!(user_version(&doozers).await, SCHEMA_VERSION);
    assert_eq!(user_version(&store.store).await, MEMORY_SCHEMA_VERSION);
    assert!(has_table(&store.store, "memories").await);
    assert!(has_table(&store.store, "memory_search").await);
    assert!(!has_table(&store.store, "sessions").await);
    assert!(!has_table(&doozers, "memories").await);
}

#[tokio::test]
async fn a_database_from_a_newer_doozers_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("memory.db");
    let instances = instances_in(dir.path()).await;
    let store = MemoryStore::open(&path, OpenOptions::new(), &instances)
        .await
        .unwrap();
    store
        .store
        .write(|conn| {
            conn.pragma_update(None, "user_version", MEMORY_SCHEMA_VERSION + 1)?;
            Ok(())
        })
        .await
        .unwrap();
    drop(store);
    let err = MemoryStore::open(&path, OpenOptions::new(), &instances)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        Error::SchemaTooNew { found, supported }
            if found == MEMORY_SCHEMA_VERSION + 1 && supported == MEMORY_SCHEMA_VERSION
    ));
}

#[tokio::test]
async fn the_journal_mode_option_applies() {
    let dir = tempfile::tempdir().unwrap();
    let options = OpenOptions::new().journal_mode(JournalMode::Delete);
    let store = MemoryStore::open(
        dir.path().join("memory.db"),
        options,
        &instances_in(dir.path()).await,
    )
    .await
    .unwrap();
    let mode: String = store
        .store
        .read(|conn| Ok(conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?))
        .await
        .unwrap();
    assert_eq!(mode, "delete");
}

#[tokio::test]
async fn vacuum_into_snapshots_the_memories() {
    let (dir, store) = open().await;
    let memory = add(&store, &owner(), new("snapshot me")).await;
    let dest = dir.path().join("snapshot.db");
    store.vacuum_into(dest.clone()).await.unwrap();
    let copy = MemoryStore::open(&dest, OpenOptions::new(), &store.instances)
        .await
        .unwrap();
    assert_eq!(copy.get(&owner(), memory.id).await.unwrap(), memory);
}

// --- Basic operations ---------------------------------------------------------------------------

#[tokio::test]
async fn add_get_edit_and_forget_round_trip() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let session = Some(SessionId::new(7));
    let added = store
        .add(
            &alice,
            NewMemory {
                content: "  likes tea  ".to_owned(),
                core: true,
                shared: false,
                source_session: session,
            },
            CAP,
            at(1_000),
        )
        .await
        .unwrap();
    assert_eq!(
        added,
        Memory {
            id: added.id,
            content: "likes tea".to_owned(),
            owner: user_owner("alice"),
            shared: false,
            core: true,
            created_at: at(1_000),
            updated_at: at(1_000),
            source_session: session,
        }
    );
    assert_eq!(store.get(&alice, added.id).await.unwrap(), added);

    let edited = store
        .edit(
            &alice,
            added.id,
            MemoryEdit {
                content: Some("likes coffee".to_owned()),
                core: Some(false),
                shared: None,
                expected_updated_at: None,
            },
            CAP,
            at(2_000),
        )
        .await
        .unwrap();
    assert_eq!(
        edited,
        Memory {
            content: "likes coffee".to_owned(),
            core: false,
            updated_at: at(2_000),
            ..added.clone()
        }
    );
    assert_eq!(store.get(&alice, added.id).await.unwrap(), edited);

    assert_eq!(store.forget(&alice, added.id).await.unwrap(), edited);
    let err = store.get(&alice, added.id).await.unwrap_err();
    assert!(matches!(err, Error::UnknownMemory(id) if id == added.id));
}

#[tokio::test]
async fn an_edit_that_changes_nothing_is_rejected() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = add(&store, &alice, new("x")).await;
    let err = store
        .edit(&alice, memory.id, MemoryEdit::default(), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
}

// --- Visibility ---------------------------------------------------------------------------------

#[tokio::test]
async fn private_memories_are_visible_only_to_their_owner_scope() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let bob = guest("bob");
    let g1 = group("telegram", "g1");
    let g2 = group("telegram", "g2");
    let g1_elsewhere = group("signal", "g1");
    let job = config_job();

    let m_alice = add(&store, &alice, new("zebra alice")).await.id;
    let m_bob = add(&store, &bob, new("zebra bob")).await.id;
    let m_g1 = add(&store, &g1, new("zebra g1")).await.id;
    let m_g2 = add(&store, &g2, new("zebra g2")).await.id;
    let m_shared = add(&store, &owner(), new_shared("zebra shared")).await.id;
    let m_job = add(&store, &job, new_shared("zebra job")).await.id;
    let all = [m_alice, m_bob, m_g1, m_g2, m_shared, m_job];

    let the_owner = owner();
    let expectations = [
        (&alice, vec![m_alice, m_shared, m_job]),
        (&bob, vec![m_bob, m_shared, m_job]),
        (&g1, vec![m_g1, m_shared, m_job]),
        (&g2, vec![m_g2, m_shared, m_job]),
        (&g1_elsewhere, vec![m_shared, m_job]),
        (&job, vec![m_shared, m_job]),
        (&the_owner, vec![m_shared, m_job]),
    ];
    for (viewer, expected) in expectations {
        assert_eq!(
            visible_to(&store, viewer, &all).await,
            expected,
            "{viewer:?}"
        );
        let mut recalled = ids(&store.recall(viewer, "zebra", 50).await.unwrap());
        recalled.sort();
        assert_eq!(recalled, expected, "recall for {viewer:?}");
    }
}

#[tokio::test]
async fn a_users_dm_memories_and_group_memories_do_not_mix() {
    let (_dir, store) = open().await;
    let alice_dm = guest("alice");
    let alice_in_group = group("telegram", "family");
    let dm = add(&store, &alice_dm, new("dm secret")).await.id;
    let in_group = add(&store, &alice_in_group, new("group note")).await.id;
    assert_eq!(visible_to(&store, &alice_dm, &[dm, in_group]).await, [dm]);
    assert_eq!(
        visible_to(&store, &alice_in_group, &[dm, in_group]).await,
        [in_group]
    );
}

#[tokio::test]
async fn a_config_job_sees_shared_memories_only_and_writes_with_no_owner() {
    let (_dir, store) = open().await;
    let job = config_job();
    let private = add(&store, &guest("alice"), new("private")).await.id;
    let shared = add(&store, &owner(), new_shared("shared")).await.id;
    assert_eq!(visible_to(&store, &job, &[private, shared]).await, [shared]);

    let written = add(&store, &job, new_shared("written by a job")).await;
    assert_eq!(written.owner, MemoryOwner::None);
    assert!(written.shared);
    // Everyone sees what it wrote.
    assert_eq!(
        visible_to(&store, &guest("bob"), &[written.id]).await,
        [written.id]
    );

    // It can't write a memory only nobody could read back.
    let err = store
        .add(&job, new("private job note"), CAP, at(1))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
    let err = store
        .edit(
            &job,
            written.id,
            MemoryEdit {
                shared: Some(false),
                ..MemoryEdit::default()
            },
            CAP,
            at(2),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
    assert!(store.get(&job, written.id).await.unwrap().shared);
}

#[tokio::test]
async fn unseen_ids_are_the_same_error_as_missing_ids() {
    let (_dir, store) = open().await;
    let (_other_dir, empty) = open().await;
    let alice = guest("alice");
    let bob = guest("bob");
    let hidden = add(&store, &alice, new("alice only")).await;
    // The same id in a database where nothing exists.
    let id = hidden.id;

    let from_hidden = [
        store.get(&bob, id).await.unwrap_err(),
        store
            .edit(&bob, id, content_edit("mine now"), CAP, at(2))
            .await
            .unwrap_err(),
        store.forget(&bob, id).await.unwrap_err(),
        store.get(&config_job(), id).await.unwrap_err(),
        store.get(&group("telegram", "g"), id).await.unwrap_err(),
    ];
    let from_missing = [
        empty.get(&bob, id).await.unwrap_err(),
        empty
            .edit(&bob, id, content_edit("mine now"), CAP, at(2))
            .await
            .unwrap_err(),
        empty.forget(&bob, id).await.unwrap_err(),
        empty.get(&config_job(), id).await.unwrap_err(),
        empty.get(&group("telegram", "g"), id).await.unwrap_err(),
    ];
    for (hidden, missing) in from_hidden.iter().zip(&from_missing) {
        assert!(matches!(hidden, Error::UnknownMemory(got) if *got == id));
        assert!(matches!(missing, Error::UnknownMemory(got) if *got == id));
        assert_eq!(hidden.to_string(), missing.to_string());
    }

    // The attempts changed nothing.
    assert_eq!(store.get(&alice, id).await.unwrap(), hidden);
}

// --- The shared-write rule ----------------------------------------------------------------------

#[tokio::test]
async fn only_a_shared_writer_can_create_a_shared_memory() {
    let (_dir, store) = open().await;
    for viewer in [guest("bob"), group("telegram", "g")] {
        let err = store
            .add(&viewer, new_shared("planted"), CAP, at(1))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
        let err = store
            .add(&viewer, new_shared_core("planted"), CAP, at(1))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    }
    assert_eq!(
        store.recall(&owner(), "planted", 10).await.unwrap(),
        Vec::new()
    );
    let ok = add(&store, &owner(), new_shared("fine")).await;
    assert!(ok.shared);
}

#[tokio::test]
async fn only_a_shared_writer_can_mark_a_memory_shared() {
    let (_dir, store) = open().await;
    let bob = guest("bob");
    let mine = add(&store, &bob, new("bob's")).await;
    let share = MemoryEdit {
        shared: Some(true),
        ..MemoryEdit::default()
    };
    let err = store
        .edit(&bob, mine.id, share.clone(), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    assert!(!store.get(&bob, mine.id).await.unwrap().shared);

    // The owner shares their own memory, and then everyone sees it.
    let theirs = add(&store, &owner(), new("owner's")).await;
    let shared = store
        .edit(&owner(), theirs.id, share, CAP, at(2))
        .await
        .unwrap();
    assert!(shared.shared);
    assert_eq!(shared.owner, user_owner("owner"));
    assert_eq!(store.get(&bob, theirs.id).await.unwrap().content, "owner's");
}

#[tokio::test]
async fn only_a_shared_writer_can_edit_or_forget_a_shared_memory() {
    let (_dir, store) = open().await;
    let bob = guest("bob");
    let shared = add(&store, &owner(), new_shared("house rules")).await;

    let err = store
        .edit(&bob, shared.id, content_edit("vandalised"), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    let unshare = MemoryEdit {
        shared: Some(false),
        ..MemoryEdit::default()
    };
    let err = store
        .edit(&bob, shared.id, unshare, CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    let err = store.forget(&bob, shared.id).await.unwrap_err();
    assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    assert_eq!(store.get(&bob, shared.id).await.unwrap(), shared);

    // A config job can change it, and so can the owner.
    let by_job = store
        .edit(
            &config_job(),
            shared.id,
            content_edit("house rules v2"),
            CAP,
            at(3),
        )
        .await
        .unwrap();
    assert_eq!(by_job.content, "house rules v2");
    store.forget(&owner(), shared.id).await.unwrap();
}

#[tokio::test]
async fn unsharing_makes_the_memory_private_to_whoever_unshared_it() {
    let (_dir, store) = open().await;
    let job_made = add(&store, &config_job(), new_shared("from a job")).await;
    let unshared = store
        .edit(
            &owner(),
            job_made.id,
            MemoryEdit {
                shared: Some(false),
                ..MemoryEdit::default()
            },
            CAP,
            at(2),
        )
        .await
        .unwrap();
    assert!(!unshared.shared);
    assert_eq!(unshared.owner, user_owner("owner"));
    assert_eq!(
        visible_to(&store, &owner(), &[job_made.id]).await,
        [job_made.id]
    );
    assert!(
        visible_to(&store, &config_job(), &[job_made.id])
            .await
            .is_empty()
    );
    assert!(
        visible_to(&store, &guest("bob"), &[job_made.id])
            .await
            .is_empty()
    );
}

// --- The per-memory limit -----------------------------------------------------------------------

#[tokio::test]
async fn content_may_be_a_thousand_characters_but_not_more() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let max = "a".repeat(MAX_MEMORY_CHARS);
    let ok = add(&store, &alice, new(&max)).await;
    assert_eq!(ok.content, max);

    let err = store
        .add(&alice, new(&"a".repeat(MAX_MEMORY_CHARS + 1)), CAP, at(1))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            Error::MemoryTooLong {
                chars: 1001,
                max: 1000
            }
        ),
        "{err:?}"
    );

    let err = store
        .edit(&alice, ok.id, content_edit(&"b".repeat(1001)), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::MemoryTooLong { .. }), "{err:?}");
    assert_eq!(store.get(&alice, ok.id).await.unwrap().content, max);
}

#[tokio::test]
async fn the_limit_counts_characters_not_bytes() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    // Two bytes each: 2,000 bytes.
    let accents = "é".repeat(1000);
    assert_eq!(add(&store, &alice, new(&accents)).await.content, accents);
    // Four bytes each.
    let emoji = "🦓".repeat(1000);
    assert_eq!(add(&store, &alice, new(&emoji)).await.content, emoji);
    let err = store
        .add(&alice, new(&"é".repeat(1001)), CAP, at(1))
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::MemoryTooLong { chars: 1001, .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn content_is_trimmed_and_must_not_be_empty() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    for blank in ["", "   ", "\n\t "] {
        let err = store.add(&alice, new(blank), CAP, at(1)).await.unwrap_err();
        assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
    }
    // Whitespace around a full-length memory doesn't count.
    let padded = format!("  {}\n", "a".repeat(MAX_MEMORY_CHARS));
    assert_eq!(
        add(&store, &alice, new(&padded)).await.content.len(),
        MAX_MEMORY_CHARS
    );
    let memory = add(&store, &alice, new("x")).await;
    let err = store
        .edit(&alice, memory.id, content_edit("  "), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
}

// --- The core cap -------------------------------------------------------------------------------

fn text(chars: usize) -> String {
    "a".repeat(chars)
}

#[tokio::test]
async fn core_memories_in_a_scope_are_capped() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let first = store
        .add(&alice, new_core(&text(60)), 100, at(1))
        .await
        .unwrap();

    let err = store
        .add(&alice, new_core(&text(41)), 100, at(2))
        .await
        .unwrap_err();
    let over = overflow(err);
    assert_eq!(over.scope, MemoryScope::Private(user_owner("alice")));
    assert_eq!(over.memories, [first]);
    assert_eq!((over.used, over.cap, over.overflow), (60, 100, 1));

    // Exactly the cap fits, and non-core memories don't count.
    store
        .add(&alice, new_core(&text(40)), 100, at(3))
        .await
        .unwrap();
    store
        .add(&alice, new(&text(500)), 100, at(4))
        .await
        .unwrap();
    assert_eq!(store.core_memories(&alice).await.unwrap().own.chars, 100);
}

#[tokio::test]
async fn each_scope_has_its_own_core_cap() {
    let (_dir, store) = open().await;
    let full = |viewer: MemoryViewer, shared: bool| {
        let store = store.clone();
        async move {
            store
                .add(
                    &viewer,
                    NewMemory {
                        shared,
                        ..new_core(&text(100))
                    },
                    100,
                    at(1),
                )
                .await
        }
    };
    // Different users, a group, a group elsewhere, and the shared scope each take a full cap.
    full(guest("alice"), false).await.unwrap();
    full(guest("bob"), false).await.unwrap();
    full(group("telegram", "g1"), false).await.unwrap();
    full(group("telegram", "g2"), false).await.unwrap();
    full(group("signal", "g1"), false).await.unwrap();
    full(owner(), false).await.unwrap();
    full(owner(), true).await.unwrap();
    full(config_job(), true).await.unwrap_err();

    // And each is then full.
    for (viewer, shared) in [(guest("alice"), false), (group("telegram", "g1"), false)] {
        let over = overflow(full(viewer, shared).await.unwrap_err());
        assert_eq!((over.used, over.overflow), (100, 100));
    }
    let over = overflow(full(owner(), true).await.unwrap_err());
    assert_eq!(over.scope, MemoryScope::Shared);
    assert_eq!(over.memories.len(), 1);
}

#[tokio::test]
async fn an_edit_that_grows_a_core_memory_is_capped() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let a = store
        .add(&alice, new_core(&text(60)), 100, at(1))
        .await
        .unwrap();
    let b = store
        .add(&alice, new_core(&text(30)), 100, at(2))
        .await
        .unwrap();

    let err = store
        .edit(&alice, a.id, content_edit(&text(71)), 100, at(3))
        .await
        .unwrap_err();
    let over = overflow(err);
    assert_eq!(over.memories, [a.clone(), b.clone()]);
    assert_eq!((over.used, over.cap, over.overflow), (90, 100, 1));
    // Rejected: nothing changed.
    assert_eq!(store.get(&alice, a.id).await.unwrap(), a);

    // The memory's own old content doesn't count twice.
    let grown = store
        .edit(&alice, a.id, content_edit(&text(70)), 100, at(3))
        .await
        .unwrap();
    assert_eq!(grown.chars(), 70);
}

#[tokio::test]
async fn an_edit_that_turns_core_on_is_capped() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let core = store
        .add(&alice, new_core(&text(60)), 100, at(1))
        .await
        .unwrap();
    let plain = store.add(&alice, new(&text(50)), 100, at(2)).await.unwrap();
    let make_core = MemoryEdit {
        core: Some(true),
        ..MemoryEdit::default()
    };

    let over = overflow(
        store
            .edit(&alice, plain.id, make_core.clone(), 100, at(3))
            .await
            .unwrap_err(),
    );
    assert_eq!(over.memories, [core]);
    assert_eq!((over.used, over.overflow), (60, 10));
    assert!(!store.get(&alice, plain.id).await.unwrap().core);

    // Shortening it in the same edit makes it fit.
    let edit = MemoryEdit {
        content: Some(text(40)),
        ..make_core
    };
    let done = store
        .edit(&alice, plain.id, edit, 100, at(3))
        .await
        .unwrap();
    assert!(done.core);
    assert_eq!(store.core_memories(&alice).await.unwrap().own.chars, 100);
}

#[tokio::test]
async fn sharing_a_core_memory_checks_the_shared_cap() {
    let (_dir, store) = open().await;
    let shared = store
        .add(&owner(), new_shared_core(&text(60)), 100, at(1))
        .await
        .unwrap();
    let mine = store
        .add(&owner(), new_core(&text(60)), 100, at(2))
        .await
        .unwrap();
    let share = MemoryEdit {
        shared: Some(true),
        ..MemoryEdit::default()
    };

    let over = overflow(
        store
            .edit(&owner(), mine.id, share.clone(), 100, at(3))
            .await
            .unwrap_err(),
    );
    assert_eq!(over.scope, MemoryScope::Shared);
    assert_eq!(over.memories, [shared]);
    assert_eq!((over.used, over.overflow), (60, 20));
    assert!(!store.get(&owner(), mine.id).await.unwrap().shared);

    // With room, it moves from the owner's scope into the shared one.
    store
        .edit(&owner(), mine.id, share, 120, at(3))
        .await
        .unwrap();
    let core = store.core_memories(&owner()).await.unwrap();
    assert_eq!(core.shared.chars, 120);
    assert_eq!(core.own, CoreScope::default());
}

#[tokio::test]
async fn unsharing_a_core_memory_checks_the_viewers_own_cap() {
    let (_dir, store) = open().await;
    let shared = store
        .add(&owner(), new_shared_core(&text(60)), 100, at(1))
        .await
        .unwrap();
    let mine = store
        .add(&owner(), new_core(&text(60)), 100, at(2))
        .await
        .unwrap();
    let unshare = MemoryEdit {
        shared: Some(false),
        ..MemoryEdit::default()
    };
    let over = overflow(
        store
            .edit(&owner(), shared.id, unshare, 100, at(3))
            .await
            .unwrap_err(),
    );
    assert_eq!(over.scope, MemoryScope::Private(user_owner("owner")));
    assert_eq!(over.memories, [mine]);
    assert_eq!(over.overflow, 20);
}

#[tokio::test]
async fn a_scope_over_a_lowered_cap_can_still_shrink() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = store
        .add(&alice, new_core(&text(80)), 100, at(1))
        .await
        .unwrap();
    // The cap was lowered to 50 since.
    let err = store
        .edit(&alice, memory.id, content_edit(&text(81)), 50, at(2))
        .await
        .unwrap_err();
    assert_eq!(overflow(err).overflow, 31);
    let shrunk = store
        .edit(&alice, memory.id, content_edit(&text(70)), 50, at(3))
        .await
        .unwrap();
    assert_eq!(shrunk.chars(), 70);
    // Other edits to it still work too.
    store
        .edit(
            &alice,
            memory.id,
            MemoryEdit {
                core: Some(true),
                ..MemoryEdit::default()
            },
            50,
            at(4),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn the_core_cap_counts_characters_not_bytes() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    store
        .add(&alice, new_core(&"é".repeat(10)), 10, at(1))
        .await
        .unwrap();
    let err = store
        .add(&alice, new_core("é"), 10, at(2))
        .await
        .unwrap_err();
    assert_eq!(overflow(err).overflow, 1);
}

#[tokio::test]
async fn forgetting_a_core_memory_frees_its_room() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = store
        .add(&alice, new_core(&text(100)), 100, at(1))
        .await
        .unwrap();
    store
        .add(&alice, new_core("x"), 100, at(2))
        .await
        .unwrap_err();
    store.forget(&alice, memory.id).await.unwrap();
    store.add(&alice, new_core("x"), 100, at(3)).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_writers_never_break_the_cap() {
    let (_dir, store) = open().await;
    // Each core memory is 100 characters and the cap is 1,000: exactly 10 of 20 fit.
    let tasks: Vec<_> = (0..20)
        .map(|i| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .add(&guest("alice"), new_core(&text(100)), 1000, at(i))
                    .await
            })
        })
        .collect();
    let mut added = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => added += 1,
            Err(err) => {
                let over = overflow(err);
                assert_eq!((over.used, over.overflow), (1000, 100));
            }
        }
    }
    assert_eq!(added, 10);
    let core = store.core_memories(&guest("alice")).await.unwrap();
    assert_eq!(core.own.memories.len(), 10);
    assert_eq!(core.own.chars, 1000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_edits_and_adds_never_break_the_cap() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let base_id = store
        .add(&alice, new_core(&text(10)), 100, at(0))
        .await
        .unwrap()
        .id;
    // Twenty tasks each try to grow the same memory by 10 and add a 10-character one.
    let tasks: Vec<_> = (1..=20)
        .map(|i| {
            let (store, alice) = (store.clone(), alice.clone());
            tokio::spawn(async move {
                let id = base_id;
                let _ = store
                    .edit(
                        &alice,
                        id,
                        content_edit(&text(10 + 10 * i as usize)),
                        100,
                        at(i),
                    )
                    .await;
                let _ = store.add(&alice, new_core(&text(10)), 100, at(i)).await;
            })
        })
        .collect();
    for task in tasks {
        task.await.unwrap();
    }
    let core = store.core_memories(&alice).await.unwrap();
    assert!(core.own.chars <= 100, "{}", core.own.chars);
}

// --- core_memories ------------------------------------------------------------------------------

#[tokio::test]
async fn core_memories_list_shared_first_then_the_sessions_own() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let s1 = add(&store, &owner(), new_shared_core("shared one")).await;
    let p1 = add(&store, &alice, new_core("alice one")).await;
    let _plain = add(&store, &alice, new("alice not core")).await;
    let s2 = add(&store, &config_job(), new_shared_core("shared two")).await;
    let _bob = add(&store, &guest("bob"), new_core("bob one")).await;
    let p2 = add(&store, &alice, new_core("alice two")).await;
    let _shared_plain = add(&store, &owner(), new_shared("shared not core")).await;

    let core = store.core_memories(&alice).await.unwrap();
    assert_eq!(core.shared.memories, [s1.clone(), s2.clone()]);
    assert_eq!(core.shared.chars, "shared one".len() + "shared two".len());
    assert_eq!(core.own.memories, [p1, p2]);
    assert_eq!(core.own.chars, "alice one".len() + "alice two".len());

    // A config job and a group see the shared ones and nothing of alice's.
    for viewer in [config_job(), group("telegram", "g")] {
        let core = store.core_memories(&viewer).await.unwrap();
        assert_eq!(core.shared.memories, [s1.clone(), s2.clone()]);
        assert_eq!(core.own, CoreScope::default());
    }
}

// --- Recall -------------------------------------------------------------------------------------

#[tokio::test]
async fn recall_ranks_by_bm25() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let one = add(&store, &alice, new("dentist")).await;
    add(&store, &alice, new("groceries on saturday")).await;
    let both = add(&store, &alice, new("dentist on tuesday")).await;
    let rare = add(&store, &alice, new("tuesday")).await;

    let found = store.recall(&alice, "dentist tuesday", 10).await.unwrap();
    // Matching both words wins; the rest follow.
    assert_eq!(found[0].id, both.id);
    let rest: Vec<_> = ids(&found[1..]);
    assert_eq!(found.len(), 3);
    assert!(rest.contains(&one.id) && rest.contains(&rare.id));
}

#[tokio::test]
async fn recall_breaks_ties_newest_first() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let old = store
        .add(&alice, new("garden notes"), CAP, at(1))
        .await
        .unwrap();
    let mid = store
        .add(&alice, new("garden notes"), CAP, at(2))
        .await
        .unwrap();
    let new_ = store
        .add(&alice, new("garden notes"), CAP, at(2))
        .await
        .unwrap();
    let found = store.recall(&alice, "garden", 10).await.unwrap();
    // Same updated_at: the higher id first.
    assert_eq!(ids(&found), [new_.id, mid.id, old.id]);

    // Touching the oldest makes it the newest.
    store
        .edit(&alice, old.id, content_edit("garden notes"), CAP, at(3))
        .await
        .unwrap();
    let found = store.recall(&alice, "garden", 10).await.unwrap();
    assert_eq!(ids(&found), [old.id, new_.id, mid.id]);
}

#[tokio::test]
async fn recall_honours_the_limit_and_includes_core_memories() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let core = add(&store, &alice, new_core("pasta night")).await;
    let plain = add(&store, &alice, new("pasta recipe")).await;
    let shared_core = add(&store, &owner(), new_shared_core("pasta budget")).await;

    let found = store.recall(&alice, "pasta", 50).await.unwrap();
    assert_eq!(found.len(), 3);
    for id in [core.id, plain.id, shared_core.id] {
        assert!(ids(&found).contains(&id));
    }
    assert_eq!(store.recall(&alice, "pasta", 2).await.unwrap().len(), 2);
    // A limit of zero still returns one.
    assert_eq!(store.recall(&alice, "pasta", 0).await.unwrap().len(), 1);
}

#[tokio::test]
async fn recall_follows_edits_and_forgets() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = add(&store, &alice, new("likes tea")).await;
    assert_eq!(
        ids(&store.recall(&alice, "tea", 10).await.unwrap()),
        [memory.id]
    );

    store
        .edit(&alice, memory.id, content_edit("likes coffee"), CAP, at(2))
        .await
        .unwrap();
    assert!(store.recall(&alice, "tea", 10).await.unwrap().is_empty());
    assert_eq!(
        ids(&store.recall(&alice, "coffee", 10).await.unwrap()),
        [memory.id]
    );

    store.forget(&alice, memory.id).await.unwrap();
    assert!(store.recall(&alice, "coffee", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn recall_with_no_words_finds_nothing() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    add(&store, &alice, new("something")).await;
    for query in ["", "   ", "-- !! ...", "\"", "*"] {
        assert!(
            store.recall(&alice, query, 10).await.unwrap().is_empty(),
            "{query:?}"
        );
    }
}

#[tokio::test]
async fn recall_matches_fts5_syntax_characters_as_text() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = add(
        &store,
        &alice,
        new(r#"the "quoted" star* rate-limit AND OR NEAR(x) note: (alpha)"#),
    )
    .await;
    let other = add(&store, &alice, new("an unrelated memory")).await;

    for query in [
        r#""quoted""#,
        r#"quoted""#,
        "star*",
        "rate-limit",
        "-limit",
        "note:",
        "AND",
        "OR",
        "NEAR(",
        "NEAR(x)",
        "(alpha)",
        "alpha)",
        "(",
        "a AND b OR c NOT d",
        "content:alpha",
        "^alpha",
        "alpha*",
    ] {
        let found = store
            .recall(&alice, query, 10)
            .await
            .unwrap_or_else(|err| panic!("{query:?}: {err}"));
        assert!(!ids(&found).contains(&other.id), "{query:?}");
    }
    // Words that are in the text find it.
    for query in [
        r#""quoted""#,
        "star*",
        "rate-limit",
        "-limit",
        "note:",
        "AND",
        "NEAR(x)",
        "(alpha)",
        "alpha*",
    ] {
        let found = store.recall(&alice, query, 10).await.unwrap();
        assert_eq!(ids(&found), [memory.id], "{query:?}");
    }
    // Operators don't act as operators: with AND, `unrelated AND nothing` would find nothing.
    let found = store
        .recall(&alice, "unrelated AND nothing", 10)
        .await
        .unwrap();
    let mut found = ids(&found);
    found.sort();
    assert_eq!(found, [memory.id, other.id]);
}

/// Renames the channel instance `old` to `new` the way the rename command does: one update of its
/// row in `doozers.db`, which `store` reads its group owners' ids from.
async fn rename_instance(store: &MemoryStore, old: &str, new: &str) {
    store
        .instances
        .rename_instance(Kind::Channel, old, new, at(0), |_| Ok(()))
        .await
        .unwrap();
}

#[tokio::test]
async fn renaming_an_instance_moves_its_group_memories_to_the_new_name() {
    let (_dir, store) = open().await;
    let mine = add(&store, &group("libera", "#giles"), new("topic is rust")).await;
    let core = add(&store, &group("libera", "#giles"), new_core("be brief")).await;
    let other_conversation = add(&store, &group("libera", "#other"), new("elsewhere")).await;
    let other_instance = add(&store, &group("web", "#giles"), new("on the web")).await;
    let user = add(&store, &owner(), new("private to the owner")).await;
    let shared = add(&store, &owner(), new_shared("for everyone")).await;
    // A shared memory keeps the group that wrote it as its author.
    let shared_by_group = add(
        &store,
        &MemoryViewer::new(group_owner("libera", "#giles"), true),
        new_shared("said in the channel"),
    )
    .await;
    let job = add(&store, &config_job(), new_shared("from a job")).await;
    assert_eq!(shared_by_group.owner, group_owner("libera", "#giles"));
    let stored_before = owners_column(&store).await;

    rename_instance(&store, "libera", "oftc").await;
    // The memory database is as it was: the owners are ids, and the id didn't change.
    assert_eq!(owners_column(&store).await, stored_before);

    let old_viewer = group("libera", "#giles");
    let new_viewer = group("oftc", "#giles");
    // Visible to the same conversation under the new name, and no longer under the old one.
    assert_eq!(
        visible_to(&store, &new_viewer, &[mine.id, core.id]).await,
        [mine.id, core.id]
    );
    assert!(
        visible_to(&store, &old_viewer, &[mine.id, core.id])
            .await
            .is_empty()
    );
    let core_memories = store.core_memories(&new_viewer).await.unwrap();
    assert_eq!(ids(&core_memories.own.memories), [core.id]);
    assert!(
        store
            .core_memories(&old_viewer)
            .await
            .unwrap()
            .own
            .memories
            .is_empty()
    );
    assert_eq!(
        store.get(&new_viewer, mine.id).await.unwrap().owner,
        group_owner("oftc", "#giles")
    );
    // The memory itself is unchanged.
    let moved = store.get(&new_viewer, mine.id).await.unwrap();
    assert_eq!(
        (moved.content.as_str(), moved.created_at, moved.updated_at),
        ("topic is rust", mine.created_at, mine.updated_at)
    );
    assert_eq!(
        store.get(&owner(), shared_by_group.id).await.unwrap().owner,
        group_owner("oftc", "#giles")
    );
    // Search follows the memory, not the old name.
    let found = store.recall(&new_viewer, "rust", 10).await.unwrap();
    assert_eq!(ids(&found), [mine.id]);

    // Other conversations of the instance moved too; the same conversation id on another
    // instance, users, and shared and ownerless memories didn't.
    assert_eq!(
        visible_to(&store, &group("oftc", "#other"), &[other_conversation.id]).await,
        [other_conversation.id]
    );
    assert_eq!(
        visible_to(&store, &group("web", "#giles"), &[other_instance.id]).await,
        [other_instance.id]
    );
    assert!(
        visible_to(&store, &new_viewer, &[other_instance.id])
            .await
            .is_empty()
    );
    assert_eq!(
        store.get(&owner(), user.id).await.unwrap().owner,
        user_owner("owner")
    );
    assert_eq!(store.get(&owner(), shared.id).await.unwrap(), shared);
    assert_eq!(store.get(&config_job(), job.id).await.unwrap(), job);
    let groups: Vec<_> = store
        .group_owners()
        .await
        .unwrap()
        .into_iter()
        .map(|g| (g.instance, g.conversation.to_string(), g.memories))
        .collect();
    assert_eq!(
        groups,
        [
            ("oftc".to_owned(), "#giles".to_owned(), 2),
            ("oftc".to_owned(), "#other".to_owned(), 1),
            ("web".to_owned(), "#giles".to_owned(), 1),
        ]
    );
}

/// `memories.owner_instance` of every row, as the database holds it.
async fn owners_column(store: &MemoryStore) -> Vec<Option<i64>> {
    store
        .store
        .read(|conn| {
            let mut stmt = conn.prepare("SELECT owner_instance FROM memories ORDER BY id")?;
            query_all(&mut stmt, [], |row| Ok(row.get(0)?))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_database_holds_the_id_of_the_instance_a_group_belongs_to() {
    let (_dir, store) = open().await;
    add(&store, &group("libera", "#giles"), new("one")).await;
    add(&store, &owner(), new("two")).await;
    let libera = store
        .instances
        .instance(Kind::Channel, "libera")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(owners_column(&store).await, [Some(libera.id.get()), None]);
    // Case doesn't make another instance.
    add(&store, &group("LIBERA", "#giles"), new("three")).await;
    assert_eq!(store.instances.instances().await.unwrap(), [libera]);
}

#[tokio::test]
async fn a_new_instance_with_the_name_of_a_removed_one_starts_with_no_memories() {
    let (_dir, store) = open().await;
    let old = add(&store, &group("libera", "#giles"), new("from before")).await;
    store
        .instances
        .remove_instance(Kind::Channel, "libera", at(1))
        .await
        .unwrap();
    // The memory still belongs to the instance that was removed, which the name no longer means.
    assert!(
        visible_to(&store, &group("libera", "#giles"), &[old.id])
            .await
            .is_empty()
    );
    let fresh = add(&store, &group("libera", "#giles"), new("from now")).await;
    assert_eq!(
        visible_to(&store, &group("libera", "#giles"), &[old.id, fresh.id]).await,
        [fresh.id]
    );
    // The listing names both, one for each instance.
    let groups = store.group_owners().await.unwrap();
    assert_eq!(groups.len(), 2);
    assert!(groups.iter().all(|g| g.instance == "libera"));
}

#[tokio::test]
async fn a_group_of_an_instance_nothing_has_created_has_no_memories_and_reading_creates_nothing() {
    let (_dir, store) = open().await;
    let viewer = group("ghost", "#giles");
    assert!(store.list(&viewer, 10).await.unwrap().is_empty());
    assert!(
        store
            .recall(&viewer, "anything", 10)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .core_memories(&viewer)
            .await
            .unwrap()
            .own
            .memories
            .is_empty()
    );
    assert!(store.instances.instances().await.unwrap().is_empty());
}

/// A memory database as version 1 left it: group owners are names.
async fn version_1_database(dir: &Path) -> PathBuf {
    let path = dir.join("agents/helper/memory.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let store = Store::open_migrating(path.clone(), OpenOptions::new(), &MEMORY_MIGRATIONS[..1])
        .await
        .unwrap();
    store
        .write(|conn| {
            conn.execute_batch(
                "INSERT INTO memories
                     (id, content, owner_kind, owner_user, owner_instance, owner_conversation,
                      shared, core, created_at, updated_at)
                 VALUES
                     (1, 'topic is rust', 'group', NULL, 'libera', '#giles', 0, 1, 1, 1),
                     (2, 'elsewhere', 'group', NULL, 'libera', '#other', 0, 0, 2, 2),
                     (3, 'on the web', 'group', NULL, 'web', '#giles', 0, 0, 3, 3),
                     (4, 'said in the channel', 'group', NULL, 'Libera', '#giles', 1, 0, 4, 4),
                     (5, 'private to the owner', 'user', 'owner', NULL, NULL, 0, 0, 5, 5),
                     (6, 'from a job', 'none', NULL, NULL, NULL, 1, 0, 6, 6);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    path
}

#[tokio::test]
async fn opening_a_version_1_database_turns_its_group_names_into_instance_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = version_1_database(dir.path()).await;
    let instances = instances_in(dir.path()).await;
    // `libera` is configured, so it has its row; `web` is only in the memory database.
    let libera = instances
        .ensure_instance(Kind::Channel, "libera")
        .await
        .unwrap();

    let store = MemoryStore::open(&path, OpenOptions::new(), &instances)
        .await
        .unwrap();
    assert_eq!(user_version(&store.store).await, MEMORY_SCHEMA_VERSION);
    let all = instances.instances().await.unwrap();
    let names: Vec<_> = all.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(
        names,
        ["libera", "web"],
        "a row for the name only the memories used"
    );
    let web = &all[1];
    // `Libera` is the same instance as `libera`.
    assert_eq!(
        owners_column(&store).await,
        [
            Some(libera.id.get()),
            Some(libera.id.get()),
            Some(web.id.get()),
            Some(libera.id.get()),
            None,
            None
        ]
    );

    // The memories read as they did, under their names.
    let viewer = group("libera", "#giles");
    let mine = store.get(&viewer, MemoryId::new(1)).await.unwrap();
    assert_eq!(mine.content, "topic is rust");
    assert_eq!(mine.owner, group_owner("libera", "#giles"));
    assert!(mine.core);
    assert_eq!(
        visible_to(
            &store,
            &viewer,
            &(1..=6).map(MemoryId::new).collect::<Vec<_>>()
        )
        .await,
        [1, 4, 6].map(MemoryId::new)
    );
    assert_eq!(
        visible_to(&store, &group("web", "#giles"), &[MemoryId::new(3)]).await,
        [MemoryId::new(3)]
    );
    // The search index still finds them, and a new memory continues the numbering.
    let found = store.recall(&viewer, "rust", 10).await.unwrap();
    assert_eq!(ids(&found), [MemoryId::new(1)]);
    let next = add(&store, &viewer, new("later")).await;
    assert_eq!(next.id, MemoryId::new(7));
    let groups: Vec<_> = store
        .group_owners()
        .await
        .unwrap()
        .into_iter()
        .map(|g| (g.instance, g.conversation.to_string(), g.memories))
        .collect();
    assert_eq!(
        groups,
        [
            ("libera".to_owned(), "#giles".to_owned(), 2),
            ("libera".to_owned(), "#other".to_owned(), 1),
            ("web".to_owned(), "#giles".to_owned(), 1),
        ]
    );
}

#[tokio::test]
async fn a_version_1_databases_groups_follow_a_rename_made_after_it_was_opened() {
    let dir = tempfile::tempdir().unwrap();
    let path = version_1_database(dir.path()).await;
    let instances = instances_in(dir.path()).await;
    let store = MemoryStore::open(&path, OpenOptions::new(), &instances)
        .await
        .unwrap();
    rename_instance(&store, "libera", "oftc").await;
    assert_eq!(
        visible_to(&store, &group("oftc", "#giles"), &[MemoryId::new(1)]).await,
        [MemoryId::new(1)]
    );
}

#[tokio::test]
async fn a_snapshot_is_a_copy_of_the_file_at_its_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = version_1_database(dir.path()).await;
    let dest = dir.path().join("snapshot.db");
    MemoryStore::snapshot(path.clone(), dest.clone())
        .await
        .unwrap();
    // Neither the file nor its copy was migrated.
    for file in [&path, &dest] {
        let conn = rusqlite::Connection::open(file).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, 1, "{}", file.display());
        let count: i64 = conn
            .query_row("SELECT count(*) FROM memories", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 6);
    }
}

fn expecting(content: &str, updated_at: Timestamp) -> MemoryEdit {
    MemoryEdit {
        expected_updated_at: Some(updated_at),
        ..content_edit(content)
    }
}

#[tokio::test]
async fn a_stale_edit_is_refused_and_changes_nothing() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = store
        .add(&alice, new("likes tea"), CAP, at(1_000))
        .await
        .unwrap();
    let changed = store
        .edit(
            &alice,
            memory.id,
            content_edit("likes coffee"),
            CAP,
            at(2_000),
        )
        .await
        .unwrap();

    // Based on the version from before the change.
    let err = store
        .edit(
            &alice,
            memory.id,
            MemoryEdit {
                core: Some(true),
                ..expecting("likes cocoa", memory.updated_at)
            },
            CAP,
            at(3_000),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::StaleMemory(id) if id == memory.id),
        "{err:?}"
    );
    assert_eq!(
        err.to_string(),
        format!("memory {} changed since it was loaded", memory.id)
    );
    // Content, flags, and updated_at are all as the other writer left them.
    assert_eq!(store.get(&alice, memory.id).await.unwrap(), changed);
    assert_eq!(changed.updated_at, at(2_000));
    assert!(!changed.core);
    assert!(store.recall(&alice, "cocoa", 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn an_edit_with_the_current_updated_at_succeeds() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = store
        .add(&alice, new("likes tea"), CAP, at(1_000))
        .await
        .unwrap();

    let edited = store
        .edit(
            &alice,
            memory.id,
            expecting("likes coffee", memory.updated_at),
            CAP,
            at(2_000),
        )
        .await
        .unwrap();
    assert_eq!(edited.content, "likes coffee");
    assert_eq!(edited.updated_at, at(2_000));

    // The new version's updated_at is the one the next edit must name.
    store
        .edit(
            &alice,
            memory.id,
            expecting("likes cocoa", edited.updated_at),
            CAP,
            at(3_000),
        )
        .await
        .unwrap();
    let err = store
        .edit(
            &alice,
            memory.id,
            expecting("likes juice", edited.updated_at),
            CAP,
            at(4_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StaleMemory(_)), "{err:?}");
    assert_eq!(
        store.get(&alice, memory.id).await.unwrap().content,
        "likes cocoa"
    );
}

#[tokio::test]
async fn an_edit_without_an_expected_updated_at_is_never_stale() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = add(&store, &alice, new("likes tea")).await;
    for (content, now) in [("likes coffee", 2_000), ("likes cocoa", 3_000)] {
        store
            .edit(&alice, memory.id, content_edit(content), CAP, at(now))
            .await
            .unwrap();
    }
    assert_eq!(
        store.get(&alice, memory.id).await.unwrap().content,
        "likes cocoa"
    );
}

#[tokio::test]
async fn the_stale_check_comes_after_visibility_and_before_the_rest() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let bob = guest("bob");
    let private = add(&store, &alice, new("alice's")).await;
    let shared = add(&store, &owner(), new_shared("for everyone")).await;
    let wrong = at(999);

    // Not visible: unknown, even though the timestamp doesn't match either.
    let err = store
        .edit(
            &bob,
            private.id,
            expecting("mine now", wrong),
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, Error::UnknownMemory(id) if id == private.id),
        "{err:?}"
    );
    let err = store
        .edit(
            &bob,
            MemoryId::new(999),
            expecting("x", wrong),
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::UnknownMemory(_)), "{err:?}");

    // Visible but stale beats the shared-write rule, the empty edit, and the content checks.
    let err = store
        .edit(&bob, shared.id, expecting("bob's", wrong), CAP, at(2_000))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StaleMemory(_)), "{err:?}");
    let err = store
        .edit(
            &alice,
            private.id,
            MemoryEdit {
                expected_updated_at: Some(wrong),
                ..MemoryEdit::default()
            },
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StaleMemory(_)), "{err:?}");
    let err = store
        .edit(
            &alice,
            private.id,
            expecting(&"x".repeat(2_000), wrong),
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StaleMemory(_)), "{err:?}");

    // With a matching timestamp those rules apply again.
    let err = store
        .edit(
            &bob,
            shared.id,
            expecting("bob's", shared.updated_at),
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::SharedWriteForbidden), "{err:?}");
    let err = store
        .edit(
            &alice,
            private.id,
            MemoryEdit {
                expected_updated_at: Some(private.updated_at),
                ..MemoryEdit::default()
            },
            CAP,
            at(2_000),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::InvalidRequest(_)), "{err:?}");
}

#[tokio::test]
async fn two_writers_loading_the_same_memory_second_one_is_refused() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let memory = store
        .add(&alice, new("lives in Oslo"), CAP, at(1_000))
        .await
        .unwrap();

    // Both load the memory, then each saves what it wants based on that version.
    let loaded_by_a = store.get(&alice, memory.id).await.unwrap();
    let loaded_by_b = store.get(&alice, memory.id).await.unwrap();
    assert_eq!(loaded_by_a, loaded_by_b);

    let saved_by_a = store
        .edit(
            &alice,
            memory.id,
            expecting("lives in Bergen", loaded_by_a.updated_at),
            CAP,
            at(2_000),
        )
        .await
        .unwrap();
    let err = store
        .edit(
            &alice,
            memory.id,
            expecting("lives in Tromsø", loaded_by_b.updated_at),
            CAP,
            at(2_001),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, Error::StaleMemory(_)), "{err:?}");
    assert_eq!(store.get(&alice, memory.id).await.unwrap(), saved_by_a);

    // After reloading, the second writer's save goes through.
    let reloaded = store.get(&alice, memory.id).await.unwrap();
    store
        .edit(
            &alice,
            memory.id,
            expecting("lives in Tromsø", reloaded.updated_at),
            CAP,
            at(3_000),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn list_orders_newest_first_with_the_id_as_tiebreak() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let a = store.add(&alice, new("a"), CAP, at(1)).await.unwrap();
    let b = store.add(&alice, new("b"), CAP, at(2)).await.unwrap();
    let c = store.add(&alice, new("c"), CAP, at(2)).await.unwrap();
    let d = store.add(&alice, new("d"), CAP, at(3)).await.unwrap();
    assert_eq!(
        ids(&store.list(&alice, 10).await.unwrap()),
        [d.id, c.id, b.id, a.id]
    );

    // An edit makes the memory the newest.
    store
        .edit(&alice, a.id, content_edit("a again"), CAP, at(4))
        .await
        .unwrap();
    let listed = store.list(&alice, 10).await.unwrap();
    assert_eq!(ids(&listed), [a.id, d.id, c.id, b.id]);
    assert_eq!(listed[0].content, "a again");
}

#[tokio::test]
async fn list_honours_the_limit() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let mut added = Vec::new();
    for ms in 1..=5 {
        added.push(
            store
                .add(&alice, new("note"), CAP, at(ms))
                .await
                .unwrap()
                .id,
        );
    }
    assert_eq!(
        ids(&store.list(&alice, 2).await.unwrap()),
        [added[4], added[3]]
    );
    assert_eq!(store.list(&alice, 50).await.unwrap().len(), 5);
    // A limit of zero still returns one.
    assert_eq!(ids(&store.list(&alice, 0).await.unwrap()), [added[4]]);
}

#[tokio::test]
async fn list_shows_shared_and_own_memories_including_core_ones() {
    let (_dir, store) = open().await;
    let alice = guest("alice");
    let bob = guest("bob");
    let team = group("slack", "C1");
    let elsewhere = group("slack", "C2");
    let other_instance = group("discord", "C1");

    let shared = store
        .add(&owner(), new_shared("for everyone"), CAP, at(1))
        .await
        .unwrap();
    let shared_core = store
        .add(&owner(), new_shared_core("house rules"), CAP, at(2))
        .await
        .unwrap();
    let alice_plain = store
        .add(&alice, new("alice plain"), CAP, at(3))
        .await
        .unwrap();
    let alice_core = store
        .add(&alice, new_core("alice core"), CAP, at(4))
        .await
        .unwrap();
    let bob_private = store.add(&bob, new("bob's"), CAP, at(5)).await.unwrap();
    let owner_private = store
        .add(&owner(), new("owner's"), CAP, at(6))
        .await
        .unwrap();
    let team_private = store.add(&team, new("team's"), CAP, at(7)).await.unwrap();
    let elsewhere_private = store
        .add(&elsewhere, new("elsewhere's"), CAP, at(8))
        .await
        .unwrap();
    let other_private = store
        .add(&other_instance, new("other instance's"), CAP, at(9))
        .await
        .unwrap();

    // Other users' private memories are excluded; shared and core ones are in.
    assert_eq!(
        ids(&store.list(&alice, 50).await.unwrap()),
        [alice_core.id, alice_plain.id, shared_core.id, shared.id]
    );
    assert_eq!(
        ids(&store.list(&bob, 50).await.unwrap()),
        [bob_private.id, shared_core.id, shared.id]
    );
    // The agent's owner sees their own private memories, not other users' or the groups'.
    assert_eq!(
        ids(&store.list(&owner(), 50).await.unwrap()),
        [owner_private.id, shared_core.id, shared.id]
    );
    // A group viewer sees only that group conversation's memories and the shared ones.
    assert_eq!(
        ids(&store.list(&team, 50).await.unwrap()),
        [team_private.id, shared_core.id, shared.id]
    );
    assert_eq!(
        ids(&store.list(&elsewhere, 50).await.unwrap()),
        [elsewhere_private.id, shared_core.id, shared.id]
    );
    assert_eq!(
        ids(&store.list(&other_instance, 50).await.unwrap()),
        [other_private.id, shared_core.id, shared.id]
    );
    // A config job sees the shared memories only.
    assert_eq!(
        ids(&store.list(&config_job(), 50).await.unwrap()),
        [shared_core.id, shared.id]
    );
}

#[tokio::test]
async fn list_of_an_empty_store_is_empty() {
    let (_dir, store) = open().await;
    assert!(store.list(&guest("alice"), 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn group_owners_lists_each_group_once_with_its_private_count() {
    let (_dir, store) = open().await;
    assert!(store.group_owners().await.unwrap().is_empty());

    let team = group("slack", "C2");
    let team_too = group("slack", "C2");
    let first = group("slack", "C1");
    let elsewhere = group("discord", "C9");
    add(&store, &team, new("one")).await;
    add(&store, &team_too, new_core("two")).await;
    add(&store, &team, new("three")).await;
    add(&store, &first, new("four")).await;
    add(&store, &elsewhere, new("five")).await;

    let owners = store.group_owners().await.unwrap();
    let summary: Vec<_> = owners
        .iter()
        .map(|g| (g.instance.as_str(), g.conversation.as_str(), g.memories))
        .collect();
    // Ordered by instance, then conversation; the same conversation id on another instance is
    // a different group.
    assert_eq!(
        summary,
        [("discord", "C9", 1), ("slack", "C1", 1), ("slack", "C2", 3)]
    );
}

#[tokio::test]
async fn group_owners_counts_private_group_memories_only() {
    let (_dir, store) = open().await;
    let owner_viewer = owner();
    let team = group("slack", "C1");
    let quiet = group("slack", "C2");

    // User-owned and ownerless memories never make a group.
    add(&store, &guest("alice"), new("alice's")).await;
    add(&store, &owner_viewer, new("owner's")).await;
    add(&store, &config_job(), new_shared("job's")).await;
    // A shared memory authored by a user doesn't either.
    add(&store, &owner_viewer, new_shared("shared by the owner")).await;
    assert!(store.group_owners().await.unwrap().is_empty());

    // A memory a group authored and then shared stays the group's as author, but it is shared
    // now, so it doesn't make the group appear.
    let shared_by_group = add(&store, &quiet, new("quiet's")).await;
    let group_with_share = MemoryViewer::new(group_owner("slack", "C2"), true);
    store
        .edit(
            &group_with_share,
            shared_by_group.id,
            MemoryEdit {
                shared: Some(true),
                ..MemoryEdit::default()
            },
            CAP,
            at(2_000),
        )
        .await
        .unwrap();
    let shared = store.get(&owner_viewer, shared_by_group.id).await.unwrap();
    assert!(shared.shared);
    assert_eq!(shared.owner, group_owner("slack", "C2"));
    assert!(store.group_owners().await.unwrap().is_empty());

    // Private group memories count, and forgetting them removes the group again.
    let kept = add(&store, &team, new("team's")).await;
    add(&store, &quiet, new("quiet's again")).await;
    let owners = store.group_owners().await.unwrap();
    assert_eq!(
        owners
            .iter()
            .map(|g| (g.instance.as_str(), g.conversation.as_str(), g.memories))
            .collect::<Vec<_>>(),
        [("slack", "C1", 1), ("slack", "C2", 1)]
    );
    store.forget(&team, kept.id).await.unwrap();
    let owners = store.group_owners().await.unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].conversation.as_str(), "C2");
}

#[tokio::test]
async fn forgetting_a_user_deletes_their_private_memories_and_detaches_their_shared_ones() {
    let (_dir, store) = open().await;
    let ann = guest("ann");
    let bob = guest("bob");
    let private = add(&store, &ann, new("ann likes tea annmarker")).await;
    add(&store, &ann, new_core("ann's core memory")).await;
    let kept = add(&store, &bob, new("bob likes coffee")).await;
    // Admin ann wrote a shared memory; it belongs to everyone.
    let admin_ann = MemoryViewer::new(user_owner("ann"), true);
    let shared = add(
        &store,
        &admin_ann,
        new_shared("the office is closed on Friday"),
    )
    .await;
    let team = group("slack", "C1");
    let group_memory = add(&store, &team, new("team's")).await;

    let ann_id = UserId::new("ann").unwrap();
    assert_eq!(store.user_memories(&ann_id).await.unwrap(), 2);
    assert_eq!(store.forget_user(&ann_id).await.unwrap(), (2, 1));
    assert_eq!(store.user_memories(&ann_id).await.unwrap(), 0);
    assert!(matches!(
        store.get(&ann, private.id).await,
        Err(Error::UnknownMemory(_))
    ));
    assert_eq!(
        store.get(&bob, kept.id).await.unwrap().content,
        "bob likes coffee"
    );
    assert_eq!(
        store.get(&team, group_memory.id).await.unwrap().content,
        "team's"
    );
    let shared = store.get(&bob, shared.id).await.unwrap();
    assert_eq!(shared.content, "the office is closed on Friday");
    assert_eq!(shared.owner, MemoryOwner::None);
    // The search index followed the deletes, and none of the words are left in the file.
    assert!(store.recall(&ann, "tea", 5).await.unwrap().is_empty());
    let copy = _dir.path().join("copy.db");
    store.vacuum_into(copy.clone()).await.unwrap();
    let bytes = std::fs::read(copy).unwrap();
    let has = |needle: &str| bytes.windows(needle.len()).any(|w| w == needle.as_bytes());
    // The tokenizer stems words, so the index holds "annmark".
    assert!(!has("annmark") && has("coffee"));

    // Again: nothing left to do.
    assert_eq!(store.forget_user(&ann_id).await.unwrap(), (0, 0));
}

#[tokio::test]
async fn a_members_channel_of_the_same_name_doesnt_take_the_global_ones_group_memories() {
    let (_dir, store) = open().await;
    let member = UserId::new("0a1b2c3d").unwrap();
    // The member's `discord` is older than the global one, so it comes first by id.
    store
        .instances
        .instance_create_owned(
            Kind::Channel,
            &member,
            "discord",
            "discord",
            &serde_json::json!({}),
            at(0),
        )
        .await
        .unwrap();
    let global = add(&store, &group("discord", "#g"), new("on the global one")).await;
    assert_eq!(global.owner, group_owner("discord", "#g"));
    let mine = add(
        &store,
        &group("0a1b2c3d:discord", "#g"),
        new("on the member's"),
    )
    .await;
    assert_eq!(mine.owner, group_owner("0a1b2c3d:discord", "#g"));

    // Each channel's group sees its own memory only.
    assert_eq!(
        visible_to(&store, &group("discord", "#g"), &[global.id, mine.id]).await,
        [global.id]
    );
    assert_eq!(
        visible_to(
            &store,
            &group("0a1b2c3d:discord", "#g"),
            &[global.id, mine.id]
        )
        .await,
        [mine.id]
    );

    // Removing the member's channel leaves the global one's memories where they were.
    assert!(
        store
            .instances
            .remove_owned_instance(Kind::Channel, &member, "discord", at(1))
            .await
            .unwrap()
    );
    assert_eq!(
        visible_to(&store, &group("discord", "#g"), &[global.id]).await,
        [global.id]
    );
    // A user's channel is never made by naming it.
    let err = store
        .add(&group("0a1b2c3d:irc", "#g"), new("nowhere"), CAP, at(2))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NoSuchInstance), "{err:?}");
}
