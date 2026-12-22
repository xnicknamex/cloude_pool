//! Mirror policy (M5-1, ADR 0013): per-host include/exclude/inherit choices,
//! effective targets from the root down, inheritance by new and moved
//! entries, the policy generation, and the upgrade of existing pools.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use cloude_pool::hosts::{HostId, Registry};
use cloude_pool::metadata::MetadataStore;
use cloude_pool::namespace::{Actor, MirrorChoice, MoveMode, Namespace, NamespaceError};
use common::schema::downgrade_to_0007;
use common::{TestPool, metadata_path, open_at, p, put_file};

use MirrorChoice::{Exclude, Include};

async fn host(store: &MetadataStore, label: &str) -> HostId {
    common::target_host(store, label).await.id
}

async fn set(ns: &Namespace, path: &str, host: HostId, choice: Option<MirrorChoice>) -> u64 {
    ns.set_mirror_choice(&p(path), host, choice, &Actor::system())
        .await
        .unwrap()
}

async fn targets(ns: &Namespace, path: &str) -> Vec<HostId> {
    ns.mirror_targets(&p(path))
        .await
        .unwrap()
        .into_iter()
        .collect()
}

#[tokio::test]
async fn the_documented_example_gives_its_target_sets() {
    let t = TestPool::new().await;
    let (a, b, c) = (
        host(&t.store, "A").await,
        host(&t.store, "B").await,
        host(&t.store, "C").await,
    );
    let ns = &t.ns;
    ns.create_dir(&p("/Photos")).await.unwrap();
    ns.create_dir(&p("/Photos/important")).await.unwrap();
    put_file(ns, "/Photos/x.jpg", 1).await;
    put_file(ns, "/Photos/important/y", 1).await;
    put_file(ns, "/Photos/temp.dat", 1).await;
    set(ns, "/Photos", c, Some(Exclude)).await;
    set(ns, "/Photos/important", c, Some(Include)).await;
    set(ns, "/Photos/temp.dat", b, Some(Exclude)).await;

    assert_eq!(targets(ns, "/").await, [a, b, c]);
    assert_eq!(targets(ns, "/Photos").await, [a, b]);
    assert_eq!(targets(ns, "/Photos/x.jpg").await, [a, b]);
    assert_eq!(targets(ns, "/Photos/important").await, [a, b, c]);
    assert_eq!(targets(ns, "/Photos/important/y").await, [a, b, c]);
    assert_eq!(targets(ns, "/Photos/temp.dat").await, [a]);
    assert_eq!(
        ns.mirror_choices(&p("/Photos")).await.unwrap(),
        BTreeMap::from([(c, Exclude)])
    );
    assert!(
        ns.mirror_choices(&p("/Photos/x.jpg"))
            .await
            .unwrap()
            .is_empty()
    );

    // A new child follows its parent's current choices, now and later.
    put_file(ns, "/Photos/new.jpg", 1).await;
    assert_eq!(targets(ns, "/Photos/new.jpg").await, [a, b]);
    set(ns, "/Photos", a, Some(Exclude)).await;
    assert_eq!(targets(ns, "/Photos/new.jpg").await, [b]);
    // Explicit exceptions below are kept: temp.dat inherits only A's change.
    assert!(targets(ns, "/Photos/temp.dat").await.is_empty());
    assert_eq!(targets(ns, "/Photos/important").await, [b, c]);
    // Back to inherit.
    set(ns, "/Photos", a, None).await;
    assert_eq!(targets(ns, "/Photos/new.jpg").await, [a, b]);
}

#[tokio::test]
async fn moves_keep_their_own_choices_and_inherit_the_rest() {
    let t = TestPool::new().await;
    let (a, b) = (host(&t.store, "A").await, host(&t.store, "B").await);
    let ns = &t.ns;
    for dir in ["/both", "/only-a"] {
        ns.create_dir(&p(dir)).await.unwrap();
    }
    set(ns, "/only-a", b, Some(Exclude)).await;
    let f = put_file(ns, "/both/f", 1).await;
    let g = put_file(ns, "/both/g", 1).await;
    set(ns, "/both/g", a, Some(Exclude)).await;

    ns.move_node(&p("/both/f"), &p("/only-a/f"), MoveMode::NoReplace)
        .await
        .unwrap();
    assert_eq!(targets(ns, "/only-a/f").await, [a]);
    assert_eq!(
        ns.mirror_targets_of(f.id).await.unwrap(),
        BTreeSet::from([a])
    );

    // g excludes A itself, and its new parent excludes B: nowhere to go,
    // so the move is refused and nothing changes.
    let refused = ns
        .move_node(&p("/both/g"), &p("/only-a/g"), MoveMode::NoReplace)
        .await;
    assert!(
        matches!(refused, Err(NamespaceError::NoMirrorTarget(_))),
        "{refused:?}"
    );
    assert_eq!(targets(ns, "/both/g").await, [b]);
    assert_eq!(ns.stat(&p("/both/g")).await.unwrap().id, g.id);

    // A deleted node keeps its last choices for work that still names it.
    ns.delete(&p("/only-a/f")).await.unwrap();
    assert_eq!(
        ns.mirror_targets_of(f.id).await.unwrap(),
        BTreeSet::from([a])
    );
}

#[tokio::test]
async fn writes_need_a_target_and_choices_are_checked() {
    let t = TestPool::new().await;
    let ns = &t.ns;
    // No host at all: nowhere to write.
    let none = ns.write_targets(&p("/f")).await;
    assert!(
        matches!(none, Err(NamespaceError::NoMirrorTarget(_))),
        "{none:?}"
    );

    let a = host(&t.store, "A").await;
    let start = ns.mirror_generation().await.unwrap();
    ns.create_dir(&p("/d")).await.unwrap();
    // A new name takes its parent's targets; a missing parent is not found.
    assert_eq!(
        ns.write_targets(&p("/d/new")).await.unwrap(),
        BTreeSet::from([a])
    );
    assert!(matches!(
        ns.write_targets(&p("/missing/new")).await,
        Err(NamespaceError::NotFound(_))
    ));

    assert_eq!(set(ns, "/d", a, Some(Exclude)).await, start + 1);
    let excluded = ns.write_targets(&p("/d/new")).await;
    assert!(
        matches!(excluded, Err(NamespaceError::NoMirrorTarget(_))),
        "{excluded:?}"
    );
    assert_eq!(set(ns, "/d", a, Some(Include)).await, start + 2);
    assert_eq!(targets(ns, "/d").await, [a]);

    // Nothing is inherited by the root: an exclude there is no choice.
    assert_eq!(set(ns, "/", a, Some(Exclude)).await, start + 3);
    assert!(ns.mirror_choices(&p("/")).await.unwrap().is_empty());
    assert!(targets(ns, "/").await.is_empty());
    assert_eq!(targets(ns, "/d").await, [a]);

    // An unknown host or path changes nothing.
    let unknown = ns
        .set_mirror_choice(&p("/d"), HostId::new(999), Some(Include), &Actor::system())
        .await;
    assert!(
        matches!(unknown, Err(NamespaceError::HostNotFound(_))),
        "{unknown:?}"
    );
    let missing = ns
        .set_mirror_choice(&p("/nope"), a, Some(Include), &Actor::system())
        .await;
    assert!(
        matches!(missing, Err(NamespaceError::NotFound(_))),
        "{missing:?}"
    );
    assert_eq!(ns.mirror_generation().await.unwrap(), start + 3);

    // A new host is no target, and no policy change, until the owner says so.
    let b = Registry::new(&t.store).create_host("B", "local").await;
    let b = b.unwrap().id;
    assert!(targets(ns, "/").await.is_empty());
    assert_eq!(ns.mirror_generation().await.unwrap(), start + 3);
    assert_eq!(set(ns, "/", b, Some(Include)).await, start + 4);
    assert_eq!(targets(ns, "/").await, [b]);
}

#[tokio::test]
async fn an_upgraded_pool_keeps_every_host_as_a_target() {
    let t = TestPool::new().await;
    let (a, b) = (host(&t.store, "A").await, host(&t.store, "B").await);
    put_file(&t.ns, "/f", 1).await;
    // From here the database is version 7: no policy tables.
    downgrade_to_0007(&metadata_path(t.dir.path())).await;
    let common::TestPool { dir, store, ns } = t;
    drop(ns);
    store.close().await;

    let (store, ns) = open_at(dir.path()).await;
    assert_eq!(targets(&ns, "/").await, [a, b]);
    assert_eq!(targets(&ns, "/f").await, [a, b]);
    assert_eq!(ns.mirror_generation().await.unwrap(), 0);
    store.close().await;
}
