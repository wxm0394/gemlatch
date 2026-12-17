use std::fs;
use std::path::Path;
use std::process::Command;

use gemlatch::delegate::worktree;
use gemlatch::redact::{RedactionConfig, Redactor};
use gemlatch::runtime_state::{Isolation, Lease, RuntimeState};
use tempfile::{TempDir, tempdir};

fn git(root: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@local",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct Fixture {
    _dir: TempDir,
    root: std::path::PathBuf,
    runtime: RuntimeState,
    lease: Lease,
}
impl Fixture {
    async fn new(scope: Option<&str>, patch_only: bool) -> Self {
        let dir = tempdir().unwrap();
        let root = dir.path().join("repo");
        fs::create_dir(&root).unwrap();
        git(&root, &["init", "-q"]);
        git(&root, &["config", "core.autocrlf", "false"]);
        fs::write(root.join("modify.bin"), [0, 1, 2, 3]).unwrap();
        fs::write(root.join("delete.bin"), [0, 3, 4, 5]).unwrap();
        fs::write(root.join("text.txt"), "base\n").unwrap();
        fs::create_dir(root.join("scoped")).unwrap();
        fs::write(root.join("scoped/initial.txt"), "base\n").unwrap();
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-qm", "base"]);
        let runtime = RuntimeState::open(dir.path(), 36991).unwrap();
        let task_id = gemlatch::runtime_state::new_managed_id();
        let repo_root = fs::canonicalize(&root).unwrap();
        let worktree_path = fs::canonicalize(dir.path()).unwrap().join("isolated");
        let lease = Lease {
            task_id: task_id.clone(),
            original_root: scope
                .map(|s| repo_root.join(s))
                .unwrap_or_else(|| repo_root.clone()),
            active_root: scope
                .map(|s| worktree_path.join(s))
                .unwrap_or_else(|| worktree_path.clone()),
            worker_pid: None,
            expires_at: gemlatch::clock::Utc::now(),
            isolation: Some(Isolation {
                repo_root,
                worktree_path,
                branch: format!("gemlatch/{task_id}"),
                base: git(&root, &["rev-parse", "HEAD"]),
                export_patch_only: patch_only,
                cargo_target_dir: None,
                private_cargo_target: false,
            }),
        };
        worktree::create(&lease, &runtime).await.unwrap();
        Self {
            _dir: dir,
            root,
            runtime,
            lease,
        }
    }
    fn redactor(&self) -> Redactor {
        Redactor::new(&RedactionConfig::default(), Some(&self.root)).unwrap()
    }
    fn isolated(&self) -> &Path {
        &self.lease.isolation.as_ref().unwrap().worktree_path
    }
    async fn cleanup(&self) {
        worktree::remove(&self.lease, &self.runtime).await.unwrap();
    }
}

#[tokio::test]
async fn failed_mixed_binary_changes_round_trip_and_cleanup_revalidates() {
    let f = Fixture::new(None, false).await;
    fs::write(f.isolated().join("modify.bin"), [0, 9, 8, 7, 6]).unwrap();
    fs::write(f.isolated().join("new.bin"), [0, 22, 33]).unwrap();
    fs::remove_file(f.isolated().join("delete.bin")).unwrap();
    fs::write(f.isolated().join("text.txt"), "updated\n").unwrap();
    let result = worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.artifact_status.as_deref(), Some("verified"));
    assert!(!result.patch_applicable);
    let patch = result.recovery_path.unwrap();
    git(
        &f.root,
        &[
            "apply",
            "--binary",
            gemlatch::sandbox::strip_verbatim_prefix(&patch)
                .to_str()
                .unwrap(),
        ],
    );
    assert_eq!(
        fs::read(f.root.join("modify.bin")).unwrap(),
        [0, 9, 8, 7, 6]
    );
    assert_eq!(fs::read(f.root.join("new.bin")).unwrap(), [0, 22, 33]);
    assert!(!f.root.join("delete.bin").exists());
    assert_eq!(
        fs::read_to_string(f.root.join("text.txt")).unwrap(),
        "updated\n"
    );
    let original = fs::read(&patch).unwrap();
    fs::write(&patch, "corrupted").unwrap();
    assert!(worktree::remove(&f.lease, &f.runtime).await.is_err());
    assert!(f.isolated().exists());
    fs::write(&patch, original).unwrap();
    f.cleanup().await;
    assert!(!f.isolated().exists());
}

#[tokio::test]
async fn complete_squash_includes_multiple_commits_and_pending_changes() {
    let f = Fixture::new(None, false).await;
    fs::write(f.isolated().join("first.txt"), "first").unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "first"]);
    fs::write(f.isolated().join("second.bin"), [0, 4, 9]).unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "second"]);
    fs::remove_file(f.isolated().join("delete.bin")).unwrap();
    fs::write(f.isolated().join("text.txt"), "pending\n").unwrap();
    let head = git(f.isolated(), &["rev-parse", "HEAD"]);
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    let commit = result.commit_sha.unwrap();
    assert_eq!(git(f.isolated(), &["rev-parse", "HEAD"]), head);
    git(&f.root, &["cherry-pick", &commit]);
    assert_eq!(
        git(&f.root, &["rev-parse", "HEAD^{tree}"]),
        result.delivery_tree.unwrap()
    );
    assert_eq!(
        fs::read_to_string(f.root.join("first.txt")).unwrap(),
        "first"
    );
    assert_eq!(fs::read(f.root.join("second.bin")).unwrap(), [0, 4, 9]);
    assert!(!f.root.join("delete.bin").exists());
    assert_eq!(
        fs::read_to_string(f.root.join("text.txt")).unwrap(),
        "pending\n"
    );
    f.cleanup().await;
}

#[tokio::test]
async fn subdirectory_delivery_excludes_other_changes_but_recovery_preserves_them() {
    let f = Fixture::new(Some("scoped"), false).await;
    fs::write(f.isolated().join("outside.txt"), "outside\n").unwrap();
    fs::write(f.lease.active_root.join("inside.bin"), [0, 8, 9]).unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "mixed scopes"]);
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    git(
        &f.root,
        &["cherry-pick", result.commit_sha.as_deref().unwrap()],
    );
    assert!(!f.root.join("outside.txt").exists());
    assert_eq!(
        fs::read(f.root.join("scoped/inside.bin")).unwrap(),
        [0, 8, 9]
    );
    assert!(
        fs::read_to_string(result.recovery_path.unwrap())
            .unwrap()
            .contains("outside.txt")
    );
    f.cleanup().await;
}

#[tokio::test]
async fn secret_patch_is_diagnostic_and_raw_binary_patch_only_is_recoverable() {
    let f = Fixture::new(None, true).await;
    fs::write(
        f.isolated().join("text.txt"),
        "api_key = \"very-long-secret-token-that-must-be-hidden\";\n",
    )
    .unwrap();
    fs::write(f.isolated().join("new.bin"), [0, 6, 8]).unwrap();
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert!(result.commit_sha.is_none());
    assert!(!result.patch_applicable);
    let diagnostic = fs::read_to_string(result.patch_path.unwrap()).unwrap();
    assert!(!diagnostic.contains("very-long-secret-token-that-must-be-hidden"));
    assert!(!diagnostic.contains("GIT binary patch"));
    git(
        &f.root,
        &[
            "apply",
            "--binary",
            gemlatch::sandbox::strip_verbatim_prefix(result.delivery_patch_path.unwrap())
                .to_str()
                .unwrap(),
        ],
    );
    assert_eq!(fs::read(f.root.join("new.bin")).unwrap(), [0, 6, 8]);
    f.cleanup().await;
}

#[tokio::test]
async fn cleanup_rejects_new_changes_after_collection_and_allows_clean_preparation() {
    let f = Fixture::new(None, false).await;
    fs::write(f.isolated().join("text.txt"), "one\n").unwrap();
    worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap();
    fs::write(f.isolated().join("text.txt"), "two\n").unwrap();
    assert!(worktree::remove(&f.lease, &f.runtime).await.is_err());
    worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap();
    f.cleanup().await;
    let clean = Fixture::new(None, false).await;
    clean.cleanup().await;
}

#[tokio::test]
async fn diverged_history_is_preserved_and_reports_retention() {
    let f = Fixture::new(None, false).await;
    git(f.isolated(), &["checkout", "--orphan", "diverged"]);
    fs::write(f.isolated().join("text.txt"), "diverged\n").unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "unrelated"]);
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.artifact_status.as_deref(), Some("worktree_retained"));
    assert!(result.recovery_path.unwrap().is_file());
    assert!(result.commit_sha.is_none());
    assert!(worktree::remove(&f.lease, &f.runtime).await.is_err());
    let original_branch = f.lease.isolation.as_ref().unwrap().branch.clone();
    git(f.isolated(), &["checkout", &original_branch]);
    worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap();
    f.cleanup().await;
}

#[tokio::test]
async fn oversized_export_and_write_failure_keep_worktree_and_report_reason() {
    let f = Fixture::new(None, false).await;
    fs::write(f.isolated().join("large.txt"), vec![b'x'; 9 * 1024 * 1024]).unwrap();
    let result = worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.artifact_status.as_deref(), Some("worktree_retained"));
    assert!(result.preservation_error.is_some());
    assert!(worktree::remove(&f.lease, &f.runtime).await.is_err());
    fs::remove_file(f.isolated().join("large.txt")).unwrap();
    f.cleanup().await;

    let f = Fixture::new(None, false).await;
    fs::write(f.isolated().join("text.txt"), "changed").unwrap();
    fs::write(f.runtime.reports().join("recovery"), "blocked directory").unwrap();
    let result = worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.artifact_status.as_deref(), Some("worktree_retained"));
    assert!(worktree::remove(&f.lease, &f.runtime).await.is_err());
    fs::remove_file(f.runtime.reports().join("recovery")).unwrap();
    worktree::collect(&f.lease, &f.runtime, false, &f.redactor())
        .await
        .unwrap();
    f.cleanup().await;
}

#[tokio::test]
async fn zero_and_single_commit_delivery_and_ignored_secrets_are_preserved() {
    let f = Fixture::new(None, false).await;
    let empty = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(empty.artifact_status.as_deref(), Some("empty"));
    assert!(empty.commit_sha.is_none());
    fs::write(f.isolated().join(".gitignore"), "ignored.env\n").unwrap();
    fs::write(f.isolated().join("ignored.env"), "SECRET=keep-me\n").unwrap();
    fs::write(f.isolated().join("first.txt"), "first\n").unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "single"]);
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    git(
        &f.root,
        &["cherry-pick", result.commit_sha.as_deref().unwrap()],
    );
    assert!(!f.root.join("ignored.env").exists());
    assert!(
        fs::read_to_string(result.recovery_path.unwrap())
            .unwrap()
            .contains("SECRET=keep-me")
    );
    f.cleanup().await;
}
#[tokio::test]
async fn merged_history_delivers_one_complete_tree_and_unicode_names() {
    let f = Fixture::new(None, false).await;
    let branch = f.lease.isolation.as_ref().unwrap().branch.clone();
    git(f.isolated(), &["checkout", "-b", "side"]);
    fs::write(f.isolated().join("side.txt"), "side\n").unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "side"]);
    git(f.isolated(), &["checkout", &branch]);
    fs::write(f.isolated().join("任务.bin"), [0, 14, 18]).unwrap();
    git(f.isolated(), &["add", "-A"]);
    git(f.isolated(), &["commit", "-qm", "main"]);
    git(
        f.isolated(),
        &["merge", "--no-ff", "-m", "merge side", "side"],
    );
    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    git(
        &f.root,
        &["cherry-pick", result.commit_sha.as_deref().unwrap()],
    );
    assert_eq!(
        git(&f.root, &["rev-parse", "HEAD^{tree}"]),
        result.delivery_tree.unwrap()
    );
    assert_eq!(fs::read(f.root.join("任务.bin")).unwrap(), [0, 14, 18]);
    assert_eq!(
        fs::read_to_string(f.root.join("side.txt")).unwrap(),
        "side\n"
    );
    f.cleanup().await;
}

#[cfg(unix)]
#[tokio::test]
async fn unix_scope_names_modes_symlinks_and_private_permissions_round_trip() {
    #[cfg(not(target_os = "macos"))]
    use std::os::unix::ffi::OsStringExt;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let mut f = Fixture::new(None, false).await;
    // APFS rejects non-UTF-8 names; both platforms still exercise literal
    // backslashes, while Linux additionally covers arbitrary filename bytes.
    #[cfg(target_os = "macos")]
    let name = std::ffi::OsString::from("scope\\literal-任务");
    #[cfg(not(target_os = "macos"))]
    let name = std::ffi::OsString::from_vec(b"scope\\literal-\xff".to_vec());
    let scope = f.isolated().join(&name);
    fs::create_dir(&scope).unwrap();
    fs::write(scope.join("run.sh"), "#!/bin/sh\necho delivered\n").unwrap();
    fs::set_permissions(scope.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("run.sh", scope.join("run-link")).unwrap();
    fs::write(f.isolated().join("outside.txt"), "recovery only\n").unwrap();
    git(f.isolated(), &["add", "-A"]);
    let index_before = git(f.isolated(), &["write-tree"]);
    f.lease.active_root = scope;

    let result = worktree::collect(&f.lease, &f.runtime, true, &f.redactor())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.artifact_status.as_deref(), Some("verified"));
    assert_eq!(git(f.isolated(), &["write-tree"]), index_before);
    let recovery = result.recovery_path.as_ref().unwrap();
    assert_eq!(
        fs::metadata(recovery).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(recovery.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    git(
        &f.root,
        &["cherry-pick", result.commit_sha.as_deref().unwrap()],
    );
    assert!(!f.root.join("outside.txt").exists());
    assert_eq!(
        fs::read_link(f.root.join(&name).join("run-link")).unwrap(),
        Path::new("run.sh")
    );
    assert_ne!(
        fs::metadata(f.root.join(&name).join("run.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
    f.cleanup().await;
}
