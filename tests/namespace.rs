//! Namespace operation tests: directories, listing, move/rename, delete, and
//! their edge cases.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use cloude_pool::namespace::CommitPrecondition;
use cloude_pool::namespace::{
    Actor, DeleteSummary, ListCursor, MAX_LIST_LIMIT, MoveMode, NamespaceError, NamespacePath,
    NodeId, NodeKind, NodePin, PathError, VersionState,
};
use common::{TestPool, names, p, put_file};

// ---------------------------------------------------------------- root/stat

#[tokio::test]
async fn root_is_an_empty_directory() {
    let t = TestPool::new().await;
    let root = t.ns.stat(&NamespacePath::root()).await.unwrap();
    assert_eq!(root.id, NodeId::ROOT);
    assert_eq!(root.kind, NodeKind::Directory);
    assert_eq!(root.parent_id, None);
    assert!(names(&t.ns, "/").await.is_empty());
}

#[tokio::test]
async fn stat_missing_path_reports_first_missing_component() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    match t.ns.stat(&p("/a/b/c")).await {
        Err(NamespaceError::NotFound(missing)) => assert_eq!(missing, p("/a/b")),
        other => panic!("expected NotFound, got {other:?}"),
    }
}

#[tokio::test]
async fn stat_through_a_file_is_not_a_directory() {
    let t = TestPool::new().await;
    put_file(&t.ns, "/f", 1).await;
    match t.ns.stat(&p("/f/x")).await {
        Err(NamespaceError::NotADirectory(at)) => assert_eq!(at, p("/f")),
        other => panic!("expected NotADirectory, got {other:?}"),
    }
}

#[tokio::test]
async fn lookup_is_case_and_normalization_insensitive_but_preserves_name() {
    let t = TestPool::new().await;
    let created = t.ns.create_dir(&p("/Caf\u{e9}")).await.unwrap();
    for spelling in ["/CAF\u{c9}", "/cafe\u{301}", "/caf\u{e9}"] {
        let found = t.ns.stat(&p(spelling)).await.unwrap();
        assert_eq!(found.id, created.id, "{spelling:?}");
        assert_eq!(found.name, "Caf\u{e9}");
    }
}

#[tokio::test]
async fn normalized_path_spellings_resolve_to_the_same_node() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    let b = t.ns.create_dir(&p("//a///b/")).await.unwrap();
    assert_eq!(t.ns.stat(&p("/a/b")).await.unwrap().id, b.id);
}

#[test]
fn invalid_paths_never_reach_the_namespace() {
    for bad in [
        "",
        "a/b",
        "/a/../b",
        "/a/./b",
        "/con",
        "/a:b",
        "/trailing.",
        "/x\0y",
    ] {
        let err: NamespaceError = NamespacePath::parse(bad).unwrap_err().into();
        assert!(matches!(err, NamespaceError::InvalidPath(_)), "{bad:?}");
    }
    assert!(matches!(
        NamespacePath::parse("relative"),
        Err(PathError::NotAbsolute)
    ));
}

// ---------------------------------------------------------------- create_dir

#[tokio::test]
async fn create_dir_makes_persistent_empty_directories() {
    let t = TestPool::new().await;
    let a = t.ns.create_dir(&p("/a")).await.unwrap();
    let b = t.ns.create_dir(&p("/a/b")).await.unwrap();
    assert_eq!(a.kind, NodeKind::Directory);
    assert_eq!(b.parent_id, Some(a.id));
    assert_eq!(a.parent_id, Some(NodeId::ROOT));
    assert_eq!(names(&t.ns, "/").await, ["a"]);
    assert_eq!(names(&t.ns, "/a").await, ["b"]);
    assert!(names(&t.ns, "/a/b").await.is_empty());
    assert_eq!(b.current_version, None);
    assert_eq!(b.size_bytes, None);
}

#[tokio::test]
async fn create_dir_requires_existing_directory_parent() {
    let t = TestPool::new().await;
    assert!(matches!(
        t.ns.create_dir(&p("/missing/child")).await,
        Err(NamespaceError::NotFound(at)) if at == p("/missing")
    ));
    put_file(&t.ns, "/file", 0).await;
    assert!(matches!(
        t.ns.create_dir(&p("/file/child")).await,
        Err(NamespaceError::NotADirectory(at)) if at == p("/file")
    ));
}

#[tokio::test]
async fn create_dir_rejects_duplicates_including_case_and_normalization_variants() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/Docs")).await.unwrap();
    put_file(&t.ns, "/Caf\u{e9}", 0).await;
    for dup in ["/Docs", "/docs", "/DOCS", "/cafe\u{301}", "/CAF\u{c9}"] {
        assert!(
            matches!(
                t.ns.create_dir(&p(dup)).await,
                Err(NamespaceError::AlreadyExists(_))
            ),
            "{dup:?}"
        );
    }
    assert!(matches!(
        t.ns.create_dir(&NamespacePath::root()).await,
        Err(NamespaceError::AlreadyExists(_))
    ));
    assert_eq!(names(&t.ns, "/").await, ["Caf\u{e9}", "Docs"]);
}

#[tokio::test]
async fn same_name_is_allowed_in_different_directories() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    t.ns.create_dir(&p("/b")).await.unwrap();
    let x1 = t.ns.create_dir(&p("/a/x")).await.unwrap();
    let x2 = t.ns.create_dir(&p("/b/x")).await.unwrap();
    assert_ne!(x1.id, x2.id);
}

#[tokio::test]
async fn creating_a_child_updates_parent_modified_time() {
    let t = TestPool::new().await;
    let a = t.ns.create_dir(&p("/a")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    t.ns.create_dir(&p("/a/b")).await.unwrap();
    let after = t.ns.stat(&p("/a")).await.unwrap();
    assert!(after.modified_at_ms > a.modified_at_ms);
    assert_eq!(after.created_at_ms, a.created_at_ms);
}

// ---------------------------------------------------------------- list_dir

#[tokio::test]
async fn list_dir_pages_in_key_order() {
    let t = TestPool::new().await;
    for name in ["delta", "Alpha", "charlie", "Bravo", "echo"] {
        t.ns.create_dir(&p(&format!("/{name}"))).await.unwrap();
    }
    let first = t.ns.list_dir(&p("/"), None, 2).await.unwrap();
    let first_names: Vec<_> = first.entries.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(first_names, ["Alpha", "Bravo"]);
    let cursor = first.next.expect("more pages");
    let second = t.ns.list_dir(&p("/"), Some(&cursor), 2).await.unwrap();
    let second_names: Vec<_> = second.entries.iter().map(|n| n.name.as_str()).collect();
    assert_eq!(second_names, ["charlie", "delta"]);
    let last =
        t.ns.list_dir(&p("/"), second.next.as_ref(), 2)
            .await
            .unwrap();
    assert_eq!(last.entries.len(), 1);
    assert_eq!(last.next, None);

    let exact = t.ns.list_dir(&p("/"), None, 5).await.unwrap();
    assert_eq!(exact.entries.len(), 5);
    assert_eq!(exact.next, None, "no phantom next page at exact fit");

    let beyond = ListCursor::from_string("zzz".into());
    assert!(
        t.ns.list_dir(&p("/"), Some(&beyond), 10)
            .await
            .unwrap()
            .entries
            .is_empty()
    );
}

#[tokio::test]
async fn list_dir_reports_files_with_sizes() {
    let t = TestPool::new().await;
    put_file(&t.ns, "/f.bin", 42).await;
    t.ns.create_dir(&p("/d")).await.unwrap();
    let page = t.ns.list_dir(&p("/"), None, 10).await.unwrap();
    let file = page.entries.iter().find(|n| n.name == "f.bin").unwrap();
    assert_eq!(file.kind, NodeKind::File);
    assert_eq!(file.size_bytes, Some(42));
    let dir = page.entries.iter().find(|n| n.name == "d").unwrap();
    assert_eq!(dir.size_bytes, None);
}

#[tokio::test]
async fn list_dir_rejects_bad_limits_files_and_missing_paths() {
    let t = TestPool::new().await;
    put_file(&t.ns, "/f", 0).await;
    for limit in [0, MAX_LIST_LIMIT + 1] {
        assert!(matches!(
            t.ns.list_dir(&p("/"), None, limit).await,
            Err(NamespaceError::InvalidLimit(l)) if l == limit
        ));
    }
    assert!(t.ns.list_dir(&p("/"), None, MAX_LIST_LIMIT).await.is_ok());
    assert!(matches!(
        t.ns.list_dir(&p("/f"), None, 10).await,
        Err(NamespaceError::NotADirectory(_))
    ));
    assert!(matches!(
        t.ns.list_dir(&p("/nope"), None, 10).await,
        Err(NamespaceError::NotFound(_))
    ));
}

// ---------------------------------------------------------------- move/rename

#[tokio::test]
async fn rename_keeps_identity_and_carries_subtree() {
    let t = TestPool::new().await;
    let a = t.ns.create_dir(&p("/a")).await.unwrap();
    let child = t.ns.create_dir(&p("/a/child")).await.unwrap();
    let file = put_file(&t.ns, "/a/child/f", 3).await;

    let renamed =
        t.ns.move_node(&p("/a"), &p("/renamed"), MoveMode::NoReplace)
            .await
            .unwrap();
    assert_eq!(renamed.id, a.id);
    assert_eq!(renamed.name, "renamed");
    assert!(matches!(
        t.ns.stat(&p("/a")).await,
        Err(NamespaceError::NotFound(_))
    ));
    assert_eq!(t.ns.stat(&p("/renamed/child")).await.unwrap().id, child.id);
    let moved_file = t.ns.stat(&p("/renamed/child/f")).await.unwrap();
    assert_eq!(moved_file.id, file.id);
    assert_eq!(moved_file.current_version, file.current_version);
}

#[tokio::test]
async fn move_between_directories_updates_parent() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/src")).await.unwrap();
    let dst = t.ns.create_dir(&p("/dst")).await.unwrap();
    let empty = t.ns.create_dir(&p("/src/empty")).await.unwrap();
    let moved =
        t.ns.move_node(&p("/src/empty"), &p("/dst/empty"), MoveMode::NoReplace)
            .await
            .unwrap();
    assert_eq!(moved.id, empty.id);
    assert_eq!(moved.parent_id, Some(dst.id));
    assert!(names(&t.ns, "/src").await.is_empty());
    assert_eq!(names(&t.ns, "/dst").await, ["empty"]);
}

#[tokio::test]
async fn case_only_rename_and_same_name_move_succeed() {
    let t = TestPool::new().await;
    let d = t.ns.create_dir(&p("/readme")).await.unwrap();
    let same =
        t.ns.move_node(&p("/readme"), &p("/readme"), MoveMode::NoReplace)
            .await
            .unwrap();
    assert_eq!(same, d, "moving onto itself is a no-op");
    let renamed =
        t.ns.move_node(&p("/readme"), &p("/README"), MoveMode::NoReplace)
            .await
            .unwrap();
    assert_eq!(renamed.id, d.id);
    assert_eq!(names(&t.ns, "/").await, ["README"]);
}

#[tokio::test]
async fn moving_a_directory_into_itself_or_a_descendant_is_rejected() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    t.ns.create_dir(&p("/a/b")).await.unwrap();
    t.ns.create_dir(&p("/a/b/c")).await.unwrap();
    for target in ["/a/a", "/a/b/a", "/a/b/c/a"] {
        assert!(
            matches!(
                t.ns.move_node(&p("/a"), &p(target), MoveMode::NoReplace)
                    .await,
                Err(NamespaceError::MoveIntoSelf { .. })
            ),
            "{target}"
        );
    }
    assert!(matches!(
        t.ns.move_node(&p("/a/b"), &p("/a/b/c/b"), MoveMode::NoReplace)
            .await,
        Err(NamespaceError::MoveIntoSelf { .. })
    ));
    // Moving a child up out of its parent is fine.
    t.ns.move_node(&p("/a/b/c"), &p("/c"), MoveMode::NoReplace)
        .await
        .unwrap();
    assert_eq!(names(&t.ns, "/").await, ["a", "c"]);
}

#[tokio::test]
async fn move_to_existing_destination_conflicts_without_replace() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/d1")).await.unwrap();
    t.ns.create_dir(&p("/d2")).await.unwrap();
    put_file(&t.ns, "/f1", 1).await;
    put_file(&t.ns, "/f2", 2).await;
    let cases = [
        ("/d1", "/d2", MoveMode::NoReplace),
        ("/d1", "/f1", MoveMode::NoReplace),
        ("/f1", "/d1", MoveMode::NoReplace),
        ("/f1", "/f2", MoveMode::NoReplace),
        // ReplaceFile never replaces or uses a directory.
        ("/d1", "/d2", MoveMode::ReplaceFile),
        ("/d1", "/f1", MoveMode::ReplaceFile),
        ("/f1", "/d1", MoveMode::ReplaceFile),
    ];
    for (from, to, mode) in cases {
        assert!(
            matches!(
                t.ns.move_node(&p(from), &p(to), mode).await,
                Err(NamespaceError::AlreadyExists(_))
            ),
            "{from} -> {to} {mode:?}"
        );
    }
    assert_eq!(names(&t.ns, "/").await, ["d1", "d2", "f1", "f2"]);
}

#[tokio::test]
async fn replace_file_move_is_atomic_and_retains_replaced_versions() {
    let t = TestPool::new().await;
    let original = put_file(&t.ns, "/doc.txt", 10).await;
    let temp = put_file(&t.ns, "/.doc.txt.tmp", 11).await;
    let moved =
        t.ns.move_node(&p("/.doc.txt.tmp"), &p("/doc.txt"), MoveMode::ReplaceFile)
            .await
            .unwrap();
    assert_eq!(moved.id, temp.id);
    assert_eq!(moved.size_bytes, Some(11));
    assert_eq!(names(&t.ns, "/").await, ["doc.txt"]);
    let old_version =
        t.ns.file_version(original.current_version.unwrap())
            .await
            .unwrap();
    assert_eq!(
        old_version.node_id,
        Some(original.id),
        "replaced version retained"
    );
}

#[tokio::test]
async fn move_errors_for_missing_paths_files_and_root() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/d")).await.unwrap();
    put_file(&t.ns, "/f", 0).await;
    assert!(matches!(
        t.ns.move_node(&p("/missing"), &p("/x"), MoveMode::NoReplace)
            .await,
        Err(NamespaceError::NotFound(_))
    ));
    assert!(matches!(
        t.ns.move_node(&p("/d"), &p("/missing/d"), MoveMode::NoReplace).await,
        Err(NamespaceError::NotFound(at)) if at == p("/missing")
    ));
    assert!(matches!(
        t.ns.move_node(&p("/d"), &p("/f/d"), MoveMode::NoReplace)
            .await,
        Err(NamespaceError::NotADirectory(_))
    ));
    assert!(matches!(
        t.ns.move_node(&NamespacePath::root(), &p("/x"), MoveMode::NoReplace)
            .await,
        Err(NamespaceError::RootImmutable(_))
    ));
    assert!(matches!(
        t.ns.move_node(&p("/d"), &NamespacePath::root(), MoveMode::NoReplace)
            .await,
        Err(NamespaceError::AlreadyExists(_))
    ));
    assert_eq!(names(&t.ns, "/").await, ["d", "f"]);
}

// ---------------------------------------------------------------- delete

#[tokio::test]
async fn delete_removes_empty_directories_and_files() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/empty")).await.unwrap();
    put_file(&t.ns, "/f", 1).await;
    let dir = t.ns.delete(&p("/empty")).await.unwrap();
    assert_eq!(
        dir,
        DeleteSummary {
            directories: 1,
            files: 0
        }
    );
    let file = t.ns.delete(&p("/f")).await.unwrap();
    assert_eq!(
        file,
        DeleteSummary {
            directories: 0,
            files: 1
        }
    );
    assert!(names(&t.ns, "/").await.is_empty());
    assert!(matches!(
        t.ns.stat(&p("/empty")).await,
        Err(NamespaceError::NotFound(_))
    ));
}

#[tokio::test]
async fn delete_of_a_non_empty_directory_removes_its_whole_subtree() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/keep")).await.unwrap();
    put_file(&t.ns, "/keep/k", 1).await;
    t.ns.create_dir(&p("/d")).await.unwrap();
    t.ns.create_dir(&p("/d/empty")).await.unwrap();
    t.ns.create_dir(&p("/d/a")).await.unwrap();
    t.ns.create_dir(&p("/d/a/b")).await.unwrap();
    let f1 = put_file(&t.ns, "/d/f1", 1).await;
    let f2 = put_file(&t.ns, "/d/a/b/f2", 2).await;
    let root_before = t.ns.stat(&p("/")).await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(5)).await;

    let summary = t.ns.delete(&p("/d")).await.unwrap();
    assert_eq!(
        summary,
        DeleteSummary {
            directories: 4,
            files: 2
        }
    );

    assert_eq!(names(&t.ns, "/").await, ["keep"]);
    assert_eq!(names(&t.ns, "/keep").await, ["k"], "siblings untouched");
    for gone in ["/d", "/d/empty", "/d/a", "/d/a/b", "/d/f1", "/d/a/b/f2"] {
        assert!(
            matches!(t.ns.stat(&p(gone)).await, Err(NamespaceError::NotFound(_))),
            "{gone}"
        );
    }
    let root_after = t.ns.stat(&p("/")).await.unwrap();
    assert!(root_after.modified_at_ms > root_before.modified_at_ms);
    // Versions of deleted files are retained for later cleanup.
    for file in [&f1, &f2] {
        let version =
            t.ns.file_version(file.current_version.unwrap())
                .await
                .unwrap();
        assert_eq!(version.state, VersionState::Committed);
        assert_eq!(version.node_id, Some(file.id));
    }
    // Every name in the deleted subtree is reusable with fresh IDs.
    let again = t.ns.create_dir(&p("/d")).await.unwrap();
    assert!(again.id > f2.id);
    assert!(
        names(&t.ns, "/d").await.is_empty(),
        "no resurrected children"
    );
}

#[tokio::test]
async fn delete_handles_deep_and_wide_trees() {
    let t = TestPool::new().await;
    let mut deep = String::new();
    for level in 0..64 {
        deep.push_str(&format!("/l{level}"));
        t.ns.create_dir(&p(&deep)).await.unwrap();
    }
    put_file(&t.ns, &format!("{deep}/leaf"), 0).await;
    let summary = t.ns.delete(&p("/l0")).await.unwrap();
    assert_eq!(
        summary,
        DeleteSummary {
            directories: 64,
            files: 1
        }
    );

    t.ns.create_dir(&p("/wide")).await.unwrap();
    for i in 0..300 {
        if i % 3 == 0 {
            put_file(&t.ns, &format!("/wide/f{i}"), 1).await;
        } else {
            t.ns.create_dir(&p(&format!("/wide/d{i}"))).await.unwrap();
        }
    }
    let summary = t.ns.delete(&p("/wide")).await.unwrap();
    assert_eq!(
        summary,
        DeleteSummary {
            directories: 201,
            files: 100
        }
    );
    assert!(names(&t.ns, "/").await.is_empty());
}

#[tokio::test]
async fn delete_counts_only_live_descendants_and_follows_moves() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    t.ns.create_dir(&p("/a/old")).await.unwrap();
    t.ns.delete(&p("/a/old")).await.unwrap();
    t.ns.create_dir(&p("/elsewhere")).await.unwrap();
    put_file(&t.ns, "/elsewhere/moved-in", 1).await;
    put_file(&t.ns, "/a/moved-out", 1).await;
    t.ns.move_node(
        &p("/elsewhere/moved-in"),
        &p("/a/moved-in"),
        MoveMode::NoReplace,
    )
    .await
    .unwrap();
    t.ns.move_node(&p("/a/moved-out"), &p("/moved-out"), MoveMode::NoReplace)
        .await
        .unwrap();

    let summary = t.ns.delete(&p("/a")).await.unwrap();
    assert_eq!(
        summary,
        DeleteSummary {
            directories: 1,
            files: 1
        }
    );
    assert_eq!(names(&t.ns, "/").await, ["elsewhere", "moved-out"]);
}

#[tokio::test]
async fn delete_refuses_root_and_missing_paths() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/d")).await.unwrap();
    assert!(matches!(
        t.ns.delete(&NamespacePath::root()).await,
        Err(NamespaceError::RootImmutable(_))
    ));
    assert!(matches!(
        t.ns.delete(&p("/nope")).await,
        Err(NamespaceError::NotFound(_))
    ));
    assert!(matches!(
        t.ns.delete(&p("/d/nope/x")).await,
        Err(NamespaceError::NotFound(at)) if at == p("/d/nope")
    ));
    assert_eq!(names(&t.ns, "/").await, ["d"]);
}

#[tokio::test]
async fn deleted_names_are_reusable_with_fresh_ids() {
    let t = TestPool::new().await;
    let first = t.ns.create_dir(&p("/x")).await.unwrap();
    t.ns.delete(&p("/x")).await.unwrap();
    let second = t.ns.create_dir(&p("/x")).await.unwrap();
    assert!(second.id > first.id, "node IDs are never reused");
    // A tombstoned file name can be reused by a directory and vice versa.
    put_file(&t.ns, "/y", 1).await;
    t.ns.delete(&p("/y")).await.unwrap();
    t.ns.create_dir(&p("/y")).await.unwrap();
}

#[tokio::test]
async fn failed_operations_leave_no_partial_changes() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/a")).await.unwrap();
    t.ns.create_dir(&p("/a/b")).await.unwrap();
    put_file(&t.ns, "/f", 1).await;
    let before_a = t.ns.stat(&p("/a")).await.unwrap();
    let before_root = t.ns.stat(&p("/")).await.unwrap();

    assert!(
        t.ns.move_node(&p("/a"), &p("/a/b/a"), MoveMode::NoReplace)
            .await
            .is_err()
    );
    assert!(
        t.ns.move_node(&p("/a"), &p("/f"), MoveMode::ReplaceFile)
            .await
            .is_err()
    );
    assert!(t.ns.delete(&p("/a/missing")).await.is_err());
    assert!(t.ns.create_dir(&p("/A")).await.is_err());

    assert_eq!(t.ns.stat(&p("/a")).await.unwrap(), before_a);
    assert_eq!(t.ns.stat(&p("/")).await.unwrap(), before_root);
    assert_eq!(names(&t.ns, "/").await, ["a", "f"]);
    assert_eq!(names(&t.ns, "/a").await, ["b"]);
}

/// Writes must name existing entries as they are stored, up to Unicode
/// normalization (ADR 0011, M3-4): a case-sensitive client must not replace
/// or delete `README.md` by naming `Readme.md`. Reads stay
/// case-insensitive, and a case-only rename of the same entry is allowed.
#[tokio::test]
async fn writes_must_spell_existing_names_as_stored() {
    let t = TestPool::new().await;
    let readme = put_file(&t.ns, "/README.md", 5).await;
    t.ns.create_dir(&p("/Docs")).await.unwrap();
    put_file(&t.ns, "/other", 3).await;
    fn spelling<T: std::fmt::Debug>(r: Result<T, NamespaceError>, at: &str, stored: &str) {
        match r {
            Err(NamespaceError::SpellingConflict { path, existing }) => {
                assert_eq!((path.to_string().as_str(), existing.as_str()), (at, stored));
            }
            other => panic!("expected a spelling conflict at {at}, got {other:?}"),
        }
    }

    // Replacing a file's content.
    let staged = t.ns.stage_version(9).await.unwrap();
    spelling(
        t.ns.commit_version(staged.id, &p("/Readme.md"), CommitPrecondition::Any)
            .await,
        "/Readme.md",
        "README.md",
    );
    // Through a differently spelled parent.
    spelling(
        t.ns.commit_version(staged.id, &p("/DOCS/new"), CommitPrecondition::Any)
            .await,
        "/DOCS",
        "Docs",
    );
    spelling(t.ns.create_dir(&p("/docs/sub")).await, "/docs", "Docs");
    // Moving onto it, or into a differently spelled parent.
    for mode in [MoveMode::Replace, MoveMode::ReplaceFile] {
        spelling(
            t.ns.move_node(&p("/other"), &p("/readme.MD"), mode).await,
            "/readme.MD",
            "README.md",
        );
    }
    spelling(
        t.ns.move_node(&p("/other"), &p("/DOCS/other"), MoveMode::NoReplace)
            .await,
        "/DOCS",
        "Docs",
    );
    let unchanged = t.ns.stat(&p("/README.md")).await.unwrap();
    assert_eq!(unchanged.current_version, readme.current_version);
    assert_eq!(names(&t.ns, "/").await, ["Docs", "other", "README.md"]);

    // The stored spelling, or a normalization variant of it, still works.
    t.ns.commit_version(staged.id, &p("/README.md"), CommitPrecondition::Any)
        .await
        .unwrap();
    put_file(&t.ns, "/Docs/caf\u{e9}", 1).await;
    let nfd = put_file(&t.ns, "/Docs/cafe\u{301}", 2).await;
    assert_eq!((nfd.name.as_str(), nfd.size_bytes), ("caf\u{e9}", Some(2)));
    t.ns.create_dir(&p("/Docs/sub")).await.unwrap();
    // Deletes and move sources need the stored spelling too.
    spelling(t.ns.delete(&p("/OTHER")).await, "/OTHER", "other");
    spelling(t.ns.delete(&p("/docs/sub")).await, "/docs", "Docs");
    spelling(
        t.ns.move_node(&p("/readme.md"), &p("/Readme.md"), MoveMode::NoReplace)
            .await,
        "/readme.md",
        "README.md",
    );
    // Reads find entries in any case; a case-only rename is allowed.
    assert_eq!(t.ns.stat(&p("/readme.md")).await.unwrap().id, readme.id);
    let renamed =
        t.ns.move_node(&p("/README.md"), &p("/Readme.md"), MoveMode::NoReplace)
            .await
            .unwrap();
    assert_eq!(
        (renamed.id, renamed.name.as_str()),
        (readme.id, "Readme.md")
    );
    t.ns.delete(&p("/other")).await.unwrap();
    assert_eq!(names(&t.ns, "/").await, ["Docs", "Readme.md"]);
}

// ---------------------------------------------------------------- node pins

/// A pinned delete or move fails, changing nothing, once the node it was
/// pinned to is no longer at the path with the same current version: a
/// newer commit, or another node put there. Without a pin, or with a pin
/// that still holds, it acts as before.
#[tokio::test]
async fn pinned_delete_and_move_fail_if_the_node_changed_in_between() {
    let t = TestPool::new().await;
    let system = Actor::system();
    let precondition_failed = |r: Result<(), NamespaceError>, path: &str| match r {
        Err(NamespaceError::PreconditionFailed { path: at, .. }) => assert_eq!(at, p(path)),
        other => panic!("expected PreconditionFailed at {path}, got {other:?}"),
    };

    // A newer version was committed after the pin was taken.
    let seen = put_file(&t.ns, "/f", 1).await;
    let pin = NodePin::of(&seen);
    let newer = put_file(&t.ns, "/f", 2).await;
    precondition_failed(
        t.ns.delete_checked(&p("/f"), Some(pin), &system)
            .await
            .map(|_| ()),
        "/f",
    );
    precondition_failed(
        t.ns.move_node_checked(&p("/f"), &p("/g"), MoveMode::NoReplace, Some(pin), &system)
            .await
            .map(|_| ()),
        "/f",
    );
    let still = t.ns.stat(&p("/f")).await.unwrap();
    assert_eq!(
        (still.id, still.current_version),
        (newer.id, newer.current_version)
    );
    assert!(matches!(
        t.ns.stat(&p("/g")).await,
        Err(NamespaceError::NotFound(_))
    ));

    // Another node was put at the path: a directory, then a new file.
    let dir = t.ns.create_dir(&p("/d")).await.unwrap();
    let dir_pin = NodePin::of(&dir);
    assert_eq!(dir_pin.version, None);
    t.ns.delete(&p("/d")).await.unwrap();
    t.ns.create_dir(&p("/d")).await.unwrap();
    precondition_failed(
        t.ns.delete_checked(&p("/d"), Some(dir_pin), &system)
            .await
            .map(|_| ()),
        "/d",
    );
    let old_file = NodePin::of(&still);
    t.ns.delete(&p("/f")).await.unwrap();
    put_file(&t.ns, "/f", 3).await;
    precondition_failed(
        t.ns.delete_checked(&p("/f"), Some(old_file), &system)
            .await
            .map(|_| ()),
        "/f",
    );
    assert_eq!(names(&t.ns, "/").await, ["d", "f"]);

    // A pin that still holds, and no pin, behave as before.
    let current = NodePin::of(&t.ns.stat(&p("/f")).await.unwrap());
    let moved =
        t.ns.move_node_checked(
            &p("/f"),
            &p("/g"),
            MoveMode::NoReplace,
            Some(current),
            &system,
        )
        .await
        .unwrap();
    assert_eq!(moved.id, current.node);
    let dir_now = NodePin::of(&t.ns.stat(&p("/d")).await.unwrap());
    t.ns.delete_checked(&p("/d"), Some(dir_now), &system)
        .await
        .unwrap();
    t.ns.delete_checked(&p("/g"), None, &system).await.unwrap();
    assert!(names(&t.ns, "/").await.is_empty());
}
