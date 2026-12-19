use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::clock::{TimeDelta, Utc};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::git_diff::git;
use crate::process::{CaptureMode, run_with_capture};
use crate::read_output::sha256_hex;
use crate::redact::Redactor;
use crate::runtime_state::{
    Isolation, IsolationResult, Lease, ManagedTaskRequest, RuntimeState, make_directory,
    write_atomic,
};
use crate::sandbox::strip_verbatim_prefix;

const MAX_PATCH_BYTES: usize = 8 * 1024 * 1024;

pub async fn prepare(root: &Path, id: &str, request: &ManagedTaskRequest) -> io::Result<Lease> {
    crate::runtime_state::validate_task_id(id)?;
    let original_root = fs::canonicalize(root)?;
    let mut lease = Lease {
        task_id: id.to_owned(),
        original_root: original_root.clone(),
        active_root: original_root.clone(),
        worker_pid: request.worker_pid,
        expires_at: Utc::now()
            + TimeDelta::seconds(request.timeout_sec.clamp(1, 86_400) as i64 + 15),
        isolation: None,
    };
    if !request.isolate {
        return Ok(lease);
    }
    let repo = checked(
        git(&original_root).args(["rev-parse", "--show-toplevel"]),
        "resolve Git repository",
        8 * 1024,
    )
    .await?;
    let repo_root = fs::canonicalize(repo.trim_end())?;
    let scope = original_root
        .strip_prefix(&repo_root)
        .map_err(io::Error::other)?;
    let reference = request.base_ref.as_deref().unwrap_or("HEAD");
    if reference.is_empty()
        || reference.starts_with('-')
        || reference.len() > 1024
        || reference.chars().any(char::is_control)
    {
        return Err(io::Error::other("invalid isolation base ref"));
    }
    let base = checked(
        git(&repo_root).args([
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{reference}^{{commit}}"),
        ]),
        "resolve isolation base",
        4096,
    )
    .await?
    .trim()
    .to_owned();
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid commit ID"));
    }
    let cache = cache_dir()?;
    // Test containment before and after directory creation to catch symlinks.
    let cache = crate::sandbox::SandboxPath::new(&repo_root)
        .map_err(io::Error::other)?
        .with_unrestricted(true)
        .resolve_for_write(cache)
        .map_err(io::Error::other)?;
    if cache.starts_with(&repo_root) {
        return Err(io::Error::other(
            "worktree cache must be outside the original repository",
        ));
    }
    let cache = make_directory(&cache)?;
    let repo_hash = sha256_hex(repo_root.as_os_str().as_encoded_bytes());
    let parent = make_directory(&cache.join(&repo_hash[..16]))?;
    let worktree_path = parent.join(id);
    if fs::symlink_metadata(&worktree_path).is_ok() {
        return Err(io::Error::other("isolation worktree path already exists"));
    }
    let cargo_target_dir = Some(if request.share_cargo_target {
        let configured = env::var_os("CARGO_TARGET_DIR").map(PathBuf::from);
        repo_root.join(configured.unwrap_or_else(|| PathBuf::from("target")))
    } else {
        parent.join(format!("{id}-target"))
    });
    lease.active_root = worktree_path.join(scope);
    lease.isolation = Some(Isolation {
        repo_root,
        worktree_path,
        branch: request
            .branch_name
            .as_deref()
            .filter(|b| {
                !b.is_empty()
                    && b.len() <= 200
                    && !b.starts_with('-')
                    && !b.contains("..")
                    && !b.chars().any(|c| c.is_control() || c.is_whitespace())
            })
            .map(str::to_owned)
            .unwrap_or_else(|| format!("gemlatch/{id}")),
        base,
        export_patch_only: request.export_patch_only,
        cargo_target_dir,
        private_cargo_target: !request.share_cargo_target,
    });
    Ok(lease)
}

#[cfg(windows)]
fn windows_cache_root(base: PathBuf) -> io::Result<PathBuf> {
    let probe = tempfile::Builder::new()
        .prefix("gemlatch-cache-")
        .tempdir_in(&base)?;
    let resolved = fs::canonicalize(probe.path())?;
    let physical = resolved
        .parent()
        .ok_or_else(|| io::Error::other("invalid cache parent"))?;
    Ok(physical.to_owned())
}

fn cache_dir() -> io::Result<PathBuf> {
    if let Some(path) = env::var_os("GEMLATCH_WORKTREE_CACHE") {
        let path = PathBuf::from(path);
        if path.is_absolute() {
            return Ok(path);
        }
        return Err(io::Error::other(
            "GEMLATCH_WORKTREE_CACHE must be an absolute path",
        ));
    }
    let base = if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(PathBuf::from)
    } else if cfg!(target_os = "macos") {
        env::home_dir().map(|home| home.join("Library/Caches"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::home_dir().map(|home| home.join(".cache")))
    };
    let base = base
        .filter(|base| base.is_absolute())
        .ok_or_else(|| io::Error::other("could not resolve the local worktree cache"))?;
    // Packaged Windows hosts can redirect new children of an existing LocalAppData
    // directory into a different physical parent. Select the physical cache upfront.
    #[cfg(windows)]
    let base = windows_cache_root(base)?;
    Ok(base.join("gemlatch").join("worktrees"))
}

fn isolation_git(root: &Path, runtime: &RuntimeState) -> Command {
    let mut cmd = git(root);
    let mut hooks = std::ffi::OsString::from("core.hooksPath=");
    hooks.push(strip_verbatim_prefix(runtime.hooks()));
    cmd.args([
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=GemLatch",
        "-c",
        "user.email=gemlatch@local",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.quotePath=true",
        "-c",
    ])
    .arg(hooks);
    cmd
}

pub async fn create(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    checked(
        isolation_git(&isolation.repo_root, runtime)
            .args(["worktree", "add", "--no-track", "-b", &isolation.branch])
            .arg(strip_verbatim_prefix(&isolation.worktree_path))
            .arg(&isolation.base),
        "create isolation worktree",
        16 * 1024,
    )
    .await?;
    Ok(())
}

pub fn validate_checkout(lease: &Lease) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    if !lease.active_root.is_dir()
        || !fs::canonicalize(&lease.active_root)?.starts_with(&isolation.worktree_path)
    {
        return Err(io::Error::other(
            "workspace subdirectory is absent from the isolation base",
        ));
    }
    if isolation.private_cargo_target {
        let target = isolation
            .cargo_target_dir
            .as_deref()
            .expect("private Cargo target");
        fs::create_dir(target)?;
        fs::write(target.join(".gemlatch-owner"), &lease.task_id)?;
    }
    Ok(())
}

/// A durable receipt binds cleanup to the exact tree reconstructed from a local,
/// private recovery artifact. It is never treated as permission to delete newer work.
#[derive(serde::Serialize, serde::Deserialize)]
struct Preservation {
    task_id: String,
    base: String,
    tree: String,
    patch_sha256: String,
    #[serde(default)]
    cleanup_allowed: bool,
}

pub(super) const FULL_SCOPE: &[&str] = &[
    "--",
    ".",
    ":(exclude,glob)**/.mcp-trash/**",
    ":(exclude,glob)**/.runtime/**",
];

pub async fn collect(
    lease: &Lease,
    runtime: &RuntimeState,
    success: bool,
    redactor: &Redactor,
) -> io::Result<Option<IsolationResult>> {
    let Some(isolation) = &lease.isolation else {
        return Ok(None);
    };
    let mut result = IsolationResult {
        isolation_branch: isolation.branch.clone(),
        ..Default::default()
    };
    if !isolation.worktree_path.exists() {
        return Err(io::Error::other(
            "isolation worktree is missing; recovery cannot be verified",
        ));
    }
    match collect_preserved(lease, runtime, success, redactor, &mut result).await {
        Ok(()) => Ok(Some(result)),
        Err(error) => {
            result.artifact_status = Some("worktree_retained".into());
            result.retained_worktree = Some(isolation.worktree_path.clone());
            result.preservation_error =
                Some(redactor.redact(crate::redact::TextKind::Output, &error.to_string()));
            Ok(Some(result))
        }
    }
}

async fn collect_preserved(
    lease: &Lease,
    runtime: &RuntimeState,
    success: bool,
    redactor: &Redactor,
    result: &mut IsolationResult,
) -> io::Result<()> {
    let isolation = lease.isolation.as_ref().expect("isolation checked");
    verify_location(isolation)?;
    let private = private_directory(lease, runtime).await?;
    // Invalidate a previous cleanup receipt before capturing a new attempt.
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&Preservation {
            task_id: lease.task_id.clone(),
            base: isolation.base.clone(),
            tree: String::new(),
            patch_sha256: String::new(),
            cleanup_allowed: false,
        })?,
    )?;
    let full_tree = current_tree(isolation, runtime).await?;
    let base_tree = object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .args(["rev-parse", &format!("{}^{{tree}}", isolation.base)]),
        "read isolation base tree",
    )
    .await?;
    let recovery = private.join("recovery.patch");
    let patch = tree_diff(isolation, runtime, &full_tree, FULL_SCOPE, true).await?;
    private_write(&recovery, patch.as_bytes())?;
    let rebuilt = replay_patch(isolation, runtime, &recovery).await?;
    if rebuilt != full_tree {
        return Err(io::Error::other(
            "recovery patch did not reconstruct the complete worktree tree",
        ));
    }
    let digest = sha256_hex(patch.as_bytes());
    let mut preservation = Preservation {
        task_id: lease.task_id.clone(),
        base: isolation.base.clone(),
        tree: full_tree.clone(),
        patch_sha256: digest.clone(),
        cleanup_allowed: false,
    };
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&preservation)?,
    )?;
    result.recovery_path = Some(recovery);
    result.recovery_sha256 = Some(digest);
    result.artifact_status = Some(
        if base_tree == full_tree {
            "empty"
        } else {
            "verified"
        }
        .into(),
    );

    // Preserve first, then reject unexpected histories. No error path loses data.
    let branch = checked(
        isolation_git(&isolation.worktree_path, runtime).args(["symbolic-ref", "--short", "HEAD"]),
        "verify isolation branch",
        4096,
    )
    .await?;
    if branch.trim() != isolation.branch {
        return Err(io::Error::other(
            "isolated worktree HEAD changed branches; worktree retained",
        ));
    }
    checked(
        isolation_git(&isolation.worktree_path, runtime).args([
            "merge-base",
            "--is-ancestor",
            &isolation.base,
            "HEAD",
        ]),
        "verify isolation base ancestry",
        4096,
    )
    .await?;
    let scope = lease
        .active_root
        .strip_prefix(&isolation.worktree_path)
        .map_err(|_| io::Error::other("task scope escaped isolation worktree"))?;
    let scope = if scope.as_os_str().is_empty() {
        std::ffi::OsString::from(".")
    } else {
        // Git uses '/' as the pathspec separator on every platform. Preserve
        // literal Unix backslashes and non-Unicode names without lossy decoding.
        let mut literal = std::ffi::OsString::from(":(literal)");
        for (index, component) in scope.components().enumerate() {
            if index != 0 {
                literal.push("/");
            }
            literal.push(component.as_os_str());
        }
        literal
    };
    let scopes = [
        std::ffi::OsString::from("--"),
        scope,
        std::ffi::OsString::from(":(exclude,glob)**/.mcp-trash/**"),
        std::ffi::OsString::from(":(exclude,glob)**/.runtime/**"),
    ];
    let deliverable_tree = capture_tree(isolation, runtime, false).await?;
    let delivery = tree_diff(isolation, runtime, &deliverable_tree, &scopes, true).await?;
    let delivery_path = private.join("delivery.patch");
    private_write(&delivery_path, delivery.as_bytes())?;
    // Identical bytes applied to the same base already rebuilt full_tree above.
    // Check the persisted delivery before reusing that verification.
    let delivery_tree = if delivery == patch {
        if crate::budgets::read_file(&delivery_path, MAX_PATCH_BYTES)? != patch.as_bytes() {
            return Err(io::Error::other(
                "saved delivery patch changed during verification",
            ));
        }
        rebuilt
    } else {
        replay_patch(isolation, runtime, &delivery_path).await?
    };
    result.delivery_tree = Some(delivery_tree.clone());
    result.delivery_patch_path = Some(delivery_path);
    let stat = checked(
        isolation_git(&isolation.worktree_path, runtime).args([
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--stat",
            &isolation.base,
            &delivery_tree,
        ]),
        "summarize complete delivery",
        64 * 1024,
    )
    .await?;
    result.diff_stat = redactor.redact(crate::redact::TextKind::Source, &stat);
    let diagnostic = tree_diff(isolation, runtime, &delivery_tree, FULL_SCOPE, false).await?;
    let binary = diagnostic.contains("Binary files ");
    let (diagnostic, hits) = redactor.redact_diff(&diagnostic);
    let applicable = hits == 0 && !binary;
    let path = runtime.reports().join(format!(
        "{}.{}",
        lease.task_id,
        if success { "patch" } else { "failed.patch" }
    ));
    let diagnostic = if applicable {
        diagnostic
    } else {
        format!(
            "# Inspection only: redacted or binary content; use the private verified recovery artifact.\n{diagnostic}"
        )
    };
    write_atomic(&path, diagnostic.as_bytes())?;
    result.patch_path = Some(path);
    result.patch_applicable = applicable;
    if success && !isolation.export_patch_only && delivery_tree != base_tree {
        let commit = object_id(
            isolation_git(&isolation.worktree_path, runtime).args([
                "commit-tree",
                &delivery_tree,
                "-p",
                &isolation.base,
                "-m",
                &format!("GemLatch task {}", lease.task_id),
            ]),
            "create complete scoped delivery commit",
        )
        .await?;
        // Keep the synthetic delivery reachable without rewriting the task's history.
        checked(
            isolation_git(&isolation.worktree_path, runtime).args([
                "update-ref",
                &format!("refs/gemlatch/deliveries/{}", lease.task_id),
                &commit,
            ]),
            "retain delivery commit",
            4096,
        )
        .await?;
        let committed_tree = object_id(
            isolation_git(&isolation.worktree_path, runtime)
                .args(["rev-parse", &format!("{commit}^{{tree}}")]),
            "verify delivery commit tree",
        )
        .await?;
        if committed_tree != delivery_tree {
            return Err(io::Error::other("delivery commit tree mismatch"));
        }
        result.merge_command = Some(format!("git cherry-pick {commit}"));
        result.commit_sha = Some(commit);
    }
    preservation.cleanup_allowed = true;
    private_write(
        &private.join("manifest.json"),
        &serde_json::to_vec_pretty(&preservation)?,
    )?;
    Ok(())
}

fn verify_location(isolation: &Isolation) -> io::Result<()> {
    if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path {
        return Err(io::Error::other("isolated workspace changed location"));
    }
    Ok(())
}

async fn object_id(cmd: &mut Command, label: &str) -> io::Result<String> {
    let id = checked(cmd, label, 4096).await?.trim().to_owned();
    if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(io::Error::other("Git returned an invalid object ID"));
    }
    Ok(id)
}

async fn current_tree(isolation: &Isolation, runtime: &RuntimeState) -> io::Result<String> {
    capture_tree(isolation, runtime, true).await
}

async fn capture_tree(
    isolation: &Isolation,
    runtime: &RuntimeState,
    include_ignored: bool,
) -> io::Result<String> {
    let temporary = tempfile::tempdir()?;
    let index = temporary.path().join("index");
    checked(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", "HEAD"]),
        "initialize preservation index",
        4096,
    )
    .await?;
    let mut add = isolation_git(&isolation.worktree_path, runtime);
    add.env("GIT_INDEX_FILE", &index).args(["add", "-A"]);
    if include_ignored {
        add.arg("--force");
    }
    checked(
        add.args(FULL_SCOPE),
        "capture complete isolated changes",
        4096,
    )
    .await?;
    object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree"),
        "capture isolated tree",
    )
    .await
}

async fn tree_diff<S: AsRef<std::ffi::OsStr>>(
    isolation: &Isolation,
    runtime: &RuntimeState,
    tree: &str,
    scope: &[S],
    binary: bool,
) -> io::Result<String> {
    let mut cmd = isolation_git(&isolation.worktree_path, runtime);
    cmd.args([
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--no-color",
        "--full-index",
    ]);
    if binary {
        cmd.arg("--binary");
    }
    cmd.args([&isolation.base, tree]).args(scope);
    checked(
        &mut cmd,
        "export complete isolated changes",
        MAX_PATCH_BYTES,
    )
    .await
}

async fn replay_patch(
    isolation: &Isolation,
    runtime: &RuntimeState,
    patch: &Path,
) -> io::Result<String> {
    let temporary = tempfile::tempdir()?;
    let index = temporary.path().join("index");
    checked(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .args(["read-tree", &isolation.base]),
        "initialize recovery verification",
        4096,
    )
    .await?;
    if fs::metadata(patch)?.len() != 0 {
        checked(
            isolation_git(&isolation.worktree_path, runtime)
                .env("GIT_INDEX_FILE", &index)
                .args(["apply", "--cached", "--binary", "--whitespace=nowarn", "--"])
                .arg(strip_verbatim_prefix(patch)),
            "verify recovery patch application",
            4096,
        )
        .await?;
    }
    object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .env("GIT_INDEX_FILE", &index)
            .arg("write-tree"),
        "verify recovered tree",
    )
    .await
}

async fn private_directory(lease: &Lease, runtime: &RuntimeState) -> io::Result<PathBuf> {
    let parent = make_directory(&runtime.reports().join("recovery"))?;
    let directory = make_directory(&parent.join(&lease.task_id))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
        fs::File::open(&parent)?.sync_all()?;
        fs::File::open(runtime.reports())?.sync_all()?;
    }
    #[cfg(windows)]
    {
        // Remove inherited access before writing raw content. Resolve the token's
        // SID, never interpolate a user name into a shell command.
        let identity = checked(
            Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]),
            "resolve recovery artifact owner",
            4096,
        )
        .await?;
        let sid = identity
            .trim()
            .split(',')
            .next_back()
            .unwrap_or("")
            .trim_matches('"');
        if !sid.starts_with("S-1-")
            || !sid
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'S' || b == b'-')
        {
            return Err(io::Error::other(
                "could not establish recovery artifact owner",
            ));
        }
        checked(
            Command::new("icacls")
                .arg(strip_verbatim_prefix(&directory))
                .args(["/inheritance:r", "/grant:r", &format!("*{sid}:(OI)(CI)F")]),
            "restrict local recovery artifact access",
            4096,
        )
        .await?;
    }
    Ok(directory)
}

fn private_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut temporary = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing private parent"))?,
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|e| e.error)?;
    #[cfg(unix)]
    fs::File::open(path.parent().expect("private parent checked"))?.sync_all()?;
    Ok(())
}

async fn verify_cleanup(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    use std::io::Read;
    let isolation = lease.isolation.as_ref().expect("isolation checked");
    let tree = current_tree(isolation, runtime).await?;
    let base_tree = object_id(
        isolation_git(&isolation.worktree_path, runtime)
            .args(["rev-parse", &format!("{}^{{tree}}", isolation.base)]),
        "read cleanup base",
    )
    .await?;
    if tree == base_tree {
        return Ok(());
    }
    let directory = private_directory(lease, runtime).await?;
    let manifest_path = directory.join("manifest.json");
    let patch_path = directory.join("recovery.patch");
    for path in [&manifest_path, &patch_path] {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Err(io::Error::other(
                "recovery artifact is not an ordinary file; worktree retained",
            ));
        }
    }
    let mut manifest = Vec::new();
    fs::File::open(manifest_path)?
        .take(16 * 1024 + 1)
        .read_to_end(&mut manifest)?;
    if manifest.len() > 16 * 1024 {
        return Err(io::Error::other("recovery manifest exceeds budget"));
    }
    let manifest: Preservation = serde_json::from_slice(&manifest)?;
    let mut patch = Vec::new();
    fs::File::open(&patch_path)?
        .take(MAX_PATCH_BYTES as u64 + 1)
        .read_to_end(&mut patch)?;
    if !manifest.cleanup_allowed
        || patch.len() > MAX_PATCH_BYTES
        || manifest.task_id != lease.task_id
        || manifest.base != isolation.base
        || manifest.tree != tree
        || manifest.patch_sha256 != sha256_hex(&patch)
        || replay_patch(isolation, runtime, &patch_path).await? != tree
    {
        return Err(io::Error::other(
            "recovery artifact no longer matches worktree; worktree retained",
        ));
    }
    Ok(())
}

pub async fn remove(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    if isolation.worktree_path.exists() {
        if fs::canonicalize(&isolation.worktree_path)? != isolation.worktree_path {
            return Err(io::Error::other("refusing to remove a relocated worktree"));
        }
        let mut last = None;
        for delay in [0, 100, 300, 800] {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            verify_cleanup(lease, runtime).await?;
            match checked(
                isolation_git(&isolation.repo_root, runtime)
                    .args(["worktree", "remove", "--force", "--"])
                    .arg(strip_verbatim_prefix(&isolation.worktree_path)),
                "remove isolation worktree",
                16 * 1024,
            )
            .await
            {
                Ok(_) => {
                    last = None;
                    break;
                }
                Err(error) => last = Some(error),
            }
        }
        if let Some(error) = last {
            return Err(error);
        }
    }
    checked(
        isolation_git(&isolation.repo_root, runtime).args(["worktree", "prune"]),
        "prune isolation worktree registration",
        16 * 1024,
    )
    .await?;
    if isolation.private_cargo_target
        && let Some(target) = &isolation.cargo_target_dir
    {
        let expected = isolation
            .worktree_path
            .with_file_name(format!("{}-target", lease.task_id));
        if target == &expected
            && fs::canonicalize(target).as_ref().ok() == Some(target)
            && fs::read_to_string(target.join(".gemlatch-owner"))
                .is_ok_and(|owner| owner == lease.task_id)
            && let Err(error) = fs::remove_dir_all(target)
        {
            eprintln!(
                "could not clean private Cargo target {}: {error}",
                target.display()
            );
        }
    }
    Ok(())
}

/// Only called after a successful `worktree add -b` and failed task insertion.
pub async fn discard_unsubmitted_branch(lease: &Lease, runtime: &RuntimeState) -> io::Result<()> {
    let Some(isolation) = &lease.isolation else {
        return Ok(());
    };
    let reference = format!("refs/heads/{}", isolation.branch);
    let branches = checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "worktree",
            "list",
            "--porcelain",
            "-z",
        ]),
        "check worktree branch ownership",
        1024 * 1024,
    )
    .await?;
    if branches
        .split('\0')
        .any(|line| line.strip_prefix("branch ") == Some(&reference))
    {
        return Err(io::Error::other(
            "branch is checked out in another worktree",
        ));
    }
    checked(
        isolation_git(&isolation.repo_root, runtime).args([
            "update-ref",
            "-d",
            &reference,
            &isolation.base,
        ]),
        "remove unsubmitted branch at its original base",
        4096,
    )
    .await?;
    Ok(())
}

async fn checked(cmd: &mut Command, label: &str, limit: usize) -> io::Result<String> {
    let result = run_with_capture(
        std::mem::replace(cmd, Command::new("git")),
        30_000,
        limit,
        CaptureMode::Prefix,
        CancellationToken::new(),
    )
    .await?;
    if result.exit_code != Some(0)
        || result.timed_out
        || result.cancelled
        || result.stdout_truncated
    {
        return Err(io::Error::other(format!(
            "{label} failed (exit {:?}, timed out {}, truncated {})",
            result.exit_code, result.timed_out, result.stdout_truncated
        )));
    }
    Ok(result.stdout)
}
