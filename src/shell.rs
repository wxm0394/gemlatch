//! Free-form shell execution. Only the *initial working directory* is checked
//! by SandboxPath; this does not constrain shell commands, paths, filesystem
//! access, network access, or privileges. This is not an OS sandbox.

use std::io;
use std::path::{Component, Path, PathBuf};

use base64::{Engine, engine::general_purpose::STANDARD};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{self, ProcessResult};
use crate::sandbox::{SandboxError, SandboxPath, strip_verbatim_prefix};

pub const DEFAULT_TIMEOUT_MS: u64 = 60_000;
pub const MAX_TIMEOUT_MS: u64 = 300_000;
pub const MAX_ACCEPTANCE_TIMEOUT_MS: u64 = 600_000;
/// Each stream retains 64 KiB of raw output: 8 KiB head + 56 KiB tail.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Shell {
    #[serde(rename = "powershell", alias = "power_shell", alias = "PowerShell")]
    PowerShell,
    #[serde(alias = "Cmd", alias = "CMD")]
    Cmd,
    #[serde(alias = "Sh", alias = "SH")]
    Sh,
}

impl Default for Shell {
    fn default() -> Self {
        Self::platform_default()
    }
}

impl Shell {
    pub fn platform_default() -> Self {
        #[cfg(windows)]
        {
            Self::PowerShell
        }
        #[cfg(not(windows))]
        {
            Self::Sh
        }
    }
}

/// Run a nonempty shell command in root or an existing, safe relative subpath.
/// The optional timeout defaults to 60s, is capped at 300s, and rejects zero.
/// On non-Windows, PowerShell requires `pwsh` on PATH and Cmd is unsupported.
pub async fn execute(
    root: &Path,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
    execute_with_sandbox(&sandbox, command, subpath, shell, timeout_ms, cancel).await
}

pub async fn execute_with_sandbox(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: Option<u64>,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments(command, timeout_ms)?;
    execute_with_sandbox_limit(
        sandbox,
        command,
        subpath,
        shell,
        timeout_ms,
        MAX_TIMEOUT_MS,
        cancel,
    )
    .await
}

pub async fn execute_with_sandbox_limit(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    timeout_ms: u64,
    max_timeout_ms: u64,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    execute_configured(
        sandbox,
        command,
        subpath,
        shell,
        (Some(timeout_ms), max_timeout_ms),
        cancel,
        None,
    )
    .await
}

pub(crate) async fn execute_configured(
    sandbox: &SandboxPath,
    command: &str,
    subpath: Option<&str>,
    shell: Shell,
    (timeout_ms, max_timeout_ms): (Option<u64>, u64),
    cancel: CancellationToken,
    cargo_target_dir: Option<&Path>,
) -> io::Result<ProcessResult> {
    let timeout_ms = validate_arguments_with_limit(command, timeout_ms, max_timeout_ms)?;
    let cwd = resolve_cwd_with_sandbox(sandbox, subpath)?;
    let mut invocation = build_command(command, shell)?;
    process::apply_clean_subprocess_env(&mut invocation);
    invocation.current_dir(strip_verbatim_prefix(cwd));
    if let Some(path) = cargo_target_dir {
        invocation.env("CARGO_TARGET_DIR", strip_verbatim_prefix(path));
    }
    process::run(invocation, timeout_ms, MAX_OUTPUT_BYTES, cancel).await
}

fn validate_arguments(command: &str, timeout_ms: Option<u64>) -> io::Result<u64> {
    validate_arguments_with_limit(command, timeout_ms, MAX_TIMEOUT_MS)
}

fn validate_arguments_with_limit(
    command: &str,
    timeout_ms: Option<u64>,
    max_timeout_ms: u64,
) -> io::Result<u64> {
    if command.trim().is_empty() {
        return Err(invalid("command must not be empty"));
    }
    if command.contains('\0') {
        return Err(invalid("command must not contain NUL"));
    }
    let timeout_ms = timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS);
    if timeout_ms == 0 {
        return Err(invalid("timeout_ms must be positive"));
    }
    Ok(timeout_ms.min(max_timeout_ms))
}

#[cfg(test)]
fn resolve_cwd(root: &Path, subpath: Option<&str>) -> io::Result<PathBuf> {
    let sandbox = SandboxPath::new(root).map_err(sandbox_error)?;
    resolve_cwd_with_sandbox(&sandbox, subpath)
}

pub(crate) fn resolve_cwd_with_sandbox(
    sandbox: &SandboxPath,
    subpath: Option<&str>,
) -> io::Result<PathBuf> {
    let relative = subpath.unwrap_or(".");
    if sandbox.is_unrestricted() {
        if relative.is_empty() || relative.contains('\0') {
            return Err(invalid("subpath must not be empty or contain NUL"));
        }
    } else {
        validate_relative_subpath(relative)?;
    }
    let cwd = sandbox
        .resolve_existing_in_root(relative)
        .map_err(sandbox_error)?;
    if !cwd.is_dir() {
        return Err(invalid("subpath must name an existing directory"));
    }
    Ok(cwd)
}

fn validate_relative_subpath(subpath: &str) -> io::Result<()> {
    // Apply Windows-like checks on every host, not only Windows. This rejects
    // drive-relative paths, UNC/verbatim paths, ADS syntax and backslash '..'.
    if subpath.is_empty()
        || subpath.contains('\0')
        || subpath.contains(':')
        || subpath.starts_with(['/', '\\'])
        || subpath.split(['/', '\\']).any(|part| part == "..")
        || Path::new(subpath).components().any(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(invalid(
            "subpath must be a safe relative path without parent traversal",
        ));
    }
    Ok(())
}

fn build_command(command: &str, shell: Shell) -> io::Result<Command> {
    match shell {
        Shell::PowerShell => {
            let program = if cfg!(windows) {
                "powershell.exe"
            } else {
                "pwsh"
            };
            let mut invocation = Command::new(program);
            let script = powershell_script(command);
            let utf16le: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
            invocation.args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &STANDARD.encode(utf16le),
            ]);
            Ok(invocation)
        }
        Shell::Cmd => cmd_command(command),
        Shell::Sh => sh_command(command),
    }
}

fn sh_command(command: &str) -> io::Result<Command> {
    let mut invocation = Command::new("sh");
    invocation.args(["-c", command]);
    Ok(invocation)
}

fn powershell_script(command: &str) -> String {
    let encoding = "$OutputEncoding = [Console]::InputEncoding = [Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false);\n";
    let code_page = if cfg!(windows) {
        "chcp 65001 > $null;\n"
    } else {
        ""
    };
    format!("{encoding}{code_page}{command}")
}

#[cfg(windows)]
fn cmd_command(command: &str) -> io::Result<Command> {
    let mut invocation = Command::new("cmd.exe");
    invocation.args(["/D", "/S", "/C"]);
    // cmd uses its own quoting rules, not the MSVC argv rules applied by arg().
    // /S strips exactly the wrapper pair; embedded quotes/metacharacters belong
    // to the explicitly supplied free-form shell command and remain unchanged.
    invocation.raw_arg(format!("\"chcp 65001>nul & {command}\""));
    Ok(invocation)
}

#[cfg(not(windows))]
fn cmd_command(_: &str) -> io::Result<Command> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "cmd is only supported on Windows",
    ))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

fn sandbox_error(error: SandboxError) -> io::Error {
    match error {
        SandboxError::Io(error) => error,
        other => io::Error::new(io::ErrorKind::InvalidInput, other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_commands_and_timeout_defaults_and_cap() {
        for command in ["", " \r\n\t", "hello\0world"] {
            assert_eq!(
                validate_arguments(command, None).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(validate_arguments("echo hi", None).unwrap(), 60_000);
        assert_eq!(
            validate_arguments("echo hi", Some(u64::MAX)).unwrap(),
            300_000
        );
        assert!(validate_arguments("echo hi", Some(0)).is_err());
        assert_eq!(validate_arguments("echo hi", Some(1)).unwrap(), 1);
    }

    #[test]
    fn rejects_absolute_drive_unc_ads_and_both_traversal_styles() {
        for path in [
            "",
            "/tmp",
            "\\tmp",
            "C:\\temp",
            "C:temp",
            "\\\\server\\share",
            "\\\\?\\C:\\temp",
            "..",
            "a/../b",
            "a\\..\\b",
            "a:stream",
            "a\0b",
        ] {
            assert!(
                validate_relative_subpath(path).is_err(),
                "accepted {path:?}"
            );
        }
        for path in [".", "a", "a/b", "资料/子目录", "a\\b", "./a"] {
            assert!(validate_relative_subpath(path).is_ok(), "rejected {path:?}");
        }
    }

    #[test]
    fn cwd_requires_existing_in_root_directory() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("资料")).unwrap();
        std::fs::write(root.path().join("file"), "test").unwrap();
        assert_eq!(
            resolve_cwd(root.path(), None).unwrap(),
            std::fs::canonicalize(root.path()).unwrap()
        );
        assert!(
            resolve_cwd(root.path(), Some("资料"))
                .unwrap()
                .ends_with("资料")
        );
        assert!(resolve_cwd(root.path(), Some("missing")).is_err());
        assert!(resolve_cwd(root.path(), Some("file")).is_err());
        assert!(resolve_cwd(root.path(), root.path().to_str()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn cwd_rejects_symlink_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.path().join("escape")).unwrap();
        assert!(resolve_cwd(root.path(), Some("escape")).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn cwd_rejects_junction_escape() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let junction = root.path().join("escape");
        let output = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(outside.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let res = resolve_cwd(root.path(), Some("escape"));
        let _ = std::fs::remove_dir(&junction);
        assert!(res.is_err());
    }

    #[test]
    fn powershell_argument_is_utf16le_base64_with_encoding_prelude() {
        let command = build_command("Write-Output '中文🙂'", Shell::PowerShell).unwrap();
        let args: Vec<_> = command
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(
            &args[..4],
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand"
            ]
        );
        let bytes = STANDARD.decode(args[4]).unwrap();
        let units: Vec<_> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let decoded = String::from_utf16(&units).unwrap();
        assert!(decoded.contains("[Console]::InputEncoding = [Console]::OutputEncoding"));
        assert!(decoded.contains("$OutputEncoding"));
        assert!(decoded.ends_with("Write-Output '中文🙂'"));
        assert_eq!(decoded.contains("chcp 65001"), cfg!(windows));
    }

    #[test]
    fn shell_deserialization_and_schema() {
        assert_eq!(Shell::default(), Shell::platform_default());
        assert_eq!(
            serde_json::from_str::<Shell>("\"powershell\"").unwrap(),
            Shell::PowerShell
        );
        assert_eq!(
            serde_json::from_str::<Shell>("\"cmd\"").unwrap(),
            Shell::Cmd
        );
        assert_eq!(serde_json::from_str::<Shell>("\"sh\"").unwrap(), Shell::Sh);
        assert!(serde_json::from_str::<Shell>("\"bash\"").is_err());
        let schema = serde_json::to_string(&schemars::schema_for!(Shell)).unwrap();
        assert!(schema.contains("powershell") && schema.contains("cmd") && schema.contains("sh"));
    }

    #[cfg(not(windows))]
    #[test]
    fn cmd_is_explicitly_unsupported() {
        assert_eq!(
            build_command("echo test", Shell::Cmd).unwrap_err().kind(),
            io::ErrorKind::Unsupported
        );
    }
}
