use std::fs;

use gemlatch::snapshot::SnapshotManager;
use gemlatch::state::WorkspaceLedger;
use gemlatch::tools::{
    AgentTools, PatchEdit, RollbackLastArgs, SafePatchArgs, ScopedExecArgs, ShellExecArgs,
};
use tokio_util::sync::CancellationToken;

#[tokio::test]
async fn interrupted_restore_blocks_mutation_but_allows_explicit_compensation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let allowlist = temp.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
    fs::write(root.join("a.txt"), b"before").unwrap();
    let snapshots = SnapshotManager::new(&root).unwrap();
    let id = snapshots.create_snapshot(&["a.txt".into()]).unwrap();
    fs::write(root.join("a.txt"), b"after").unwrap();
    snapshots.restore_snapshot(Some(&id)).unwrap();
    let journal_path = root.join(".mcp-trash").join(&id).join("restore.json");
    let mut journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    // Persisted state of an interruption after replacement, before commit.
    journal["status"] = "restoring".into();
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();
    let tools = AgentTools::new(&root, allowlist)
        .unwrap()
        .with_shell_exec(true);
    let recovery = tools.recovery_status();
    assert_eq!(recovery["pending"][0]["snapshot_id"], id);
    assert_eq!(recovery["pending"][0]["status"], "restoring");
    assert_eq!(recovery["pending"][0]["file_count"], 1);
    assert!(recovery["pending"][0].get("files").is_none());
    assert!(recovery["pending"][0]["journal_path"].is_string());
    let edit = || SafePatchArgs {
        edits: vec![PatchEdit {
            path: "a.txt".into(),
            old_str: "before".into(),
            new_str: "unexpected".into(),
            expect: None,
            expected_sha256: None,
            create: false,
        }],
        verify: None,
    };
    let patch = tools.safe_patch(edit(), CancellationToken::new()).await;
    let scoped = tools
        .scoped_exec(
            ScopedExecArgs {
                preset: "cargo_check".into(),
                args: None,
                timeout_ms: Some(1000),
                    compact: None,
                },
            CancellationToken::new(),
        )
        .await;
    let shell = tools
        .shell_exec(
            ShellExecArgs {
                command: "echo unexpected > marker.txt".into(),
                subpath: None,
                shell: None,
                timeout_ms: Some(1000),
                    compact: None,
                },
            CancellationToken::new(),
        )
        .await;
    for result in [patch, scoped, shell] {
        assert!(result.contains("unfinished restore"), "{result}");
    }
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"before");
    assert!(!root.join("marker.txt").exists());
    let compensation = tools
        .rollback_last(RollbackLastArgs {
            snapshot_id: Some(id.clone()),
        })
        .await;
    assert!(compensation.contains("compensated"), "{compensation}");
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"after");
    assert_eq!(tools.recovery_status()["pending"], serde_json::json!([]));
    let restored = tools
        .rollback_last(RollbackLastArgs {
            snapshot_id: Some(id),
        })
        .await;
    assert!(!restored.starts_with("[ERROR]"), "{restored}");
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"before");
    let resumed = tools.safe_patch(edit(), CancellationToken::new()).await;
    assert!(!resumed.starts_with("[ERROR]"), "{resumed}");
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"unexpected");
}

#[tokio::test]
async fn preflight_failure_preserves_files_and_invalidates_previous_validation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let allowlist = temp.path().join("allowlist.toml");
    fs::write(&allowlist, include_str!("../allowlist.toml")).unwrap();
    fs::write(root.join("a.txt"), b"before-a").unwrap();
    fs::write(root.join("b.txt"), b"before-b").unwrap();
    let snapshots = SnapshotManager::new(&root).unwrap();
    let id = snapshots
        .create_snapshot(&["a.txt".into(), "b.txt".into()])
        .unwrap();
    fs::write(root.join("a.txt"), b"after-a").unwrap();
    fs::write(root.join("b.txt"), b"after-b").unwrap();
    WorkspaceLedger::load(&root)
        .unwrap()
        .record_check(true, "ok")
        .unwrap();
    fs::remove_file(root.join(".mcp-trash").join(&id).join("content/b.txt")).unwrap();
    let tools = AgentTools::new(&root, allowlist).unwrap();
    let result = tools
        .rollback_last(RollbackLastArgs {
            snapshot_id: Some(id),
        })
        .await;
    assert!(result.starts_with("[ERROR]"), "{result}");
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"after-a");
    assert_eq!(fs::read(root.join("b.txt")).unwrap(), b"after-b");
    let ledger = WorkspaceLedger::load(&root).unwrap();
    assert!(ledger.data().last_check.as_ref().unwrap().stale);
    assert!(ledger.data().last_rollback.is_none());
}
