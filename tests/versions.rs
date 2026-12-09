//! File metadata and the staged/committed version model.

#![allow(clippy::expect_used, clippy::unwrap_used)]

mod common;

use cloude_pool::namespace::{
    CommitPrecondition, FileVersionId, NamespaceError, NamespacePath, NodeKind, VersionState,
};
use common::{TestPool, names, p, put_file};

#[tokio::test]
async fn staged_version_is_invisible_until_committed() {
    let t = TestPool::new().await;
    let staged = t.ns.stage_version(5).await.unwrap();
    assert_eq!(staged.state, VersionState::Staged);
    assert_eq!(staged.node_id, None);
    assert_eq!(staged.committed_at_ms, None);
    assert!(names(&t.ns, "/").await.is_empty());

    let node =
        t.ns.commit_version(staged.id, &p("/new.bin"), CommitPrecondition::MustNotExist)
            .await
            .unwrap();
    assert_eq!(node.kind, NodeKind::File);
    assert_eq!(node.current_version, Some(staged.id));
    assert_eq!(node.size_bytes, Some(5));
    let committed = t.ns.file_version(staged.id).await.unwrap();
    assert_eq!(committed.state, VersionState::Committed);
    assert_eq!(committed.node_id, Some(node.id));
    assert!(committed.committed_at_ms.is_some());
}

#[tokio::test]
async fn empty_files_are_supported() {
    let t = TestPool::new().await;
    let node = put_file(&t.ns, "/empty", 0).await;
    assert_eq!(node.size_bytes, Some(0));
    assert_eq!(t.ns.stat(&p("/empty")).await.unwrap().size_bytes, Some(0));
}

#[tokio::test]
async fn replacing_a_file_keeps_identity_and_retains_previous_version() {
    let t = TestPool::new().await;
    let v1 = put_file(&t.ns, "/doc", 1).await;
    let staged = t.ns.stage_version(2).await.unwrap();
    let v2 =
        t.ns.commit_version(staged.id, &p("/doc"), CommitPrecondition::Any)
            .await
            .unwrap();
    assert_eq!(v2.id, v1.id, "replacement keeps the node");
    assert_eq!(v2.size_bytes, Some(2));
    assert_ne!(v2.current_version, v1.current_version);
    let old =
        t.ns.file_version(v1.current_version.unwrap())
            .await
            .unwrap();
    assert_eq!(old.state, VersionState::Committed, "old version retained");
    assert_eq!(old.node_id, Some(v1.id));
}

#[tokio::test]
async fn commit_through_case_variant_is_refused_and_a_normalization_variant_keeps_the_name() {
    let t = TestPool::new().await;
    let original = put_file(&t.ns, "/Notes caf\u{e9}.txt", 1).await;
    // Another case is another name for a case-sensitive client: refused,
    // the file keeps its version (owner decision, ADR 0011 M3-4).
    let staged = t.ns.stage_version(9).await.unwrap();
    assert!(matches!(
        t.ns.commit_version(
            staged.id,
            &p("/NOTES CAF\u{c9}.TXT"),
            CommitPrecondition::Any
        )
        .await,
        Err(NamespaceError::SpellingConflict { .. })
    ));
    let kept = t.ns.stat(&p("/Notes caf\u{e9}.txt")).await.unwrap();
    assert_eq!(kept.current_version, original.current_version);
    // The same name in another Unicode normalization replaces the content
    // and keeps the stored spelling.
    let replaced = put_file(&t.ns, "/Notes cafe\u{301}.txt", 9).await;
    assert_eq!(replaced.id, original.id);
    assert_eq!(replaced.name, "Notes caf\u{e9}.txt");
    assert_eq!(names(&t.ns, "/").await, ["Notes caf\u{e9}.txt"]);
}

#[tokio::test]
async fn preconditions_guard_replacement() {
    let t = TestPool::new().await;
    let file = put_file(&t.ns, "/f", 1).await;
    let current = file.current_version.unwrap();

    let a = t.ns.stage_version(2).await.unwrap();
    match t
        .ns
        .commit_version(a.id, &p("/f"), CommitPrecondition::MustNotExist)
        .await
    {
        Err(NamespaceError::PreconditionFailed { current: found, .. }) => {
            assert_eq!(found, Some(current));
        }
        other => panic!("expected PreconditionFailed, got {other:?}"),
    }
    let stale = a.id;
    assert!(matches!(
        t.ns.commit_version(a.id, &p("/f"), CommitPrecondition::CurrentVersion(stale))
            .await,
        Err(NamespaceError::PreconditionFailed { .. })
    ));
    assert!(matches!(
        t.ns.commit_version(
            a.id,
            &p("/absent"),
            CommitPrecondition::CurrentVersion(current)
        )
        .await,
        Err(NamespaceError::PreconditionFailed { current: None, .. })
    ));
    // Failed commits change nothing: the file and the staged version are intact.
    assert_eq!(t.ns.stat(&p("/f")).await.unwrap(), file);
    assert_eq!(
        t.ns.file_version(a.id).await.unwrap().state,
        VersionState::Staged
    );
    assert_eq!(names(&t.ns, "/").await, ["f"]);

    let updated =
        t.ns.commit_version(a.id, &p("/f"), CommitPrecondition::CurrentVersion(current))
            .await
            .unwrap();
    assert_eq!(updated.current_version, Some(a.id));
}

#[tokio::test]
async fn commit_rejects_directories_missing_parents_and_root() {
    let t = TestPool::new().await;
    t.ns.create_dir(&p("/dir")).await.unwrap();
    put_file(&t.ns, "/file", 0).await;
    let v = t.ns.stage_version(1).await.unwrap();
    assert!(matches!(
        t.ns.commit_version(v.id, &p("/dir"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::IsADirectory(_))
    ));
    assert!(matches!(
        t.ns.commit_version(v.id, &NamespacePath::root(), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::IsADirectory(_))
    ));
    assert!(matches!(
        t.ns.commit_version(v.id, &p("/missing/f"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::NotFound(_))
    ));
    assert!(matches!(
        t.ns.commit_version(v.id, &p("/file/f"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::NotADirectory(_))
    ));
    assert_eq!(
        t.ns.file_version(v.id).await.unwrap().state,
        VersionState::Staged
    );
}

#[tokio::test]
async fn a_version_commits_at_most_once_and_abandoned_versions_never_commit() {
    let t = TestPool::new().await;
    let v = t.ns.stage_version(1).await.unwrap();
    t.ns.commit_version(v.id, &p("/a"), CommitPrecondition::Any)
        .await
        .unwrap();
    assert!(matches!(
        t.ns.commit_version(v.id, &p("/b"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::VersionNotStaged {
            state: VersionState::Committed,
            ..
        })
    ));
    assert!(matches!(
        t.ns.abandon_version(v.id).await,
        Err(NamespaceError::VersionNotStaged { .. })
    ));

    let w = t.ns.stage_version(1).await.unwrap();
    t.ns.abandon_version(w.id).await.unwrap();
    assert_eq!(
        t.ns.file_version(w.id).await.unwrap().state,
        VersionState::Abandoned
    );
    assert!(matches!(
        t.ns.commit_version(w.id, &p("/c"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::VersionNotStaged {
            state: VersionState::Abandoned,
            ..
        })
    ));
    assert_eq!(names(&t.ns, "/").await, ["a"]);
}

#[tokio::test]
async fn unknown_versions_and_oversized_files_are_rejected() {
    let t = TestPool::new().await;
    let unknown = FileVersionId::new(9_999);
    assert!(matches!(
        t.ns.file_version(unknown).await,
        Err(NamespaceError::VersionNotFound(id)) if id == unknown
    ));
    assert!(matches!(
        t.ns.commit_version(unknown, &p("/x"), CommitPrecondition::Any)
            .await,
        Err(NamespaceError::VersionNotFound(_))
    ));
    assert!(matches!(
        t.ns.abandon_version(unknown).await,
        Err(NamespaceError::VersionNotFound(_))
    ));
    assert!(names(&t.ns, "/").await.is_empty());
    assert!(matches!(
        t.ns.stage_version(u64::MAX).await,
        Err(NamespaceError::SizeTooLarge(u64::MAX))
    ));
    assert!(t.ns.stage_version(i64::MAX as u64).await.is_ok());
}

#[tokio::test]
async fn deleting_a_file_retains_its_versions() {
    let t = TestPool::new().await;
    let file = put_file(&t.ns, "/gone", 7).await;
    t.ns.delete(&p("/gone")).await.unwrap();
    let version =
        t.ns.file_version(file.current_version.unwrap())
            .await
            .unwrap();
    assert_eq!(version.state, VersionState::Committed);
    assert_eq!(version.node_id, Some(file.id));
}
