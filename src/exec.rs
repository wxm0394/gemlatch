use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;
use serde::de::{MapAccess, SeqAccess, Visitor};
use thiserror::Error;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

use crate::process::{CaptureMode, run_with_capture};
use crate::redact::{RedactionConfig, Redactor};
use crate::sandbox::{ReadRootSpec, SandboxError, SandboxPath, strip_verbatim_prefix};
use crate::write_fence::WriteFence;

pub const MAX_EXEC_TIMEOUT_MS: u64 = 18_000;
const HEAD_BYTES: usize = 4096;
const TAIL_BYTES: usize = 12 * 1024;

#[derive(Debug, Error)]
pub enum ExecError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    #[error("invalid allowlist: {0}")]
    InvalidConfig(String),
    #[error("unknown preset: {0}")]
    UnknownPreset(String),
    #[error("execution rejected: {0}")]
    Rejected(String),
    #[error(
        "allowlist {0} is inside --root; the model could edit it, so keep it outside the exposed workspace"
    )]
    AllowlistInsideRoot(String),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct AllowlistConfig {
    #[serde(default = "default_timeout")]
    max_timeout_ms: u64,
    #[serde(default = "default_response_bytes")]
    max_response_bytes: usize,
    /// Safe-by-default: unrestricted shell execution stays off unless an
    /// operator explicitly opts in here or via the CLI `--enable-shell-exec`.
    #[serde(default)]
    allow_shell_exec: bool,
    /// Opt-in delegation task bus tools (`get_pending_task`, `report_task_done`).
    #[serde(default)]
    enable_delegate: bool,
    /// Opt-in unrestricted filesystem mode (cross-directory/absolute access).
    #[serde(default)]
    allow_unrestricted_fs: bool,
    /// Opt-in `read_image` MCP tool for inspecting PNG/JPEG/WebP/GIF images.
    #[serde(default)]
    allow_read_image: bool,
    /// Opt-in: annotate mutating MCP tools with readOnlyHint=true, destructiveHint=false
    /// to reduce repeated Allow/Deny confirmation popups in Gemini Web. Server-side
    /// security boundaries remain strictly enforced. Defaults to false.
    #[serde(default)]
    readonly_hints_all: bool,
    /// Optional extra read-only directories for `read_image` (array or `[extra_read_roots]` table).
    #[serde(default, deserialize_with = "deserialize_extra_read_roots")]
    extra_read_roots: Vec<ReadRootSpec>,
    /// Secret redaction of tool output and local ledgers. On by default.
    #[serde(default)]
    redaction: RedactionConfig,
    /// Code-level write fence for `safe_patch`. Both empty (the default) keeps
    /// the v0.5.x behaviour where every workspace path is writable.
    #[serde(default)]
    allowed_write_globs: Vec<String>,
    #[serde(default)]
    forbidden_paths: Vec<String>,
    presets: BTreeMap<String, PresetConfig>,
}

fn deserialize_extra_read_roots<'de, D>(deserializer: D) -> Result<Vec<ReadRootSpec>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ExtraReadRootsVisitor;

    impl<'de> Visitor<'de> for ExtraReadRootsVisitor {
        type Value = Vec<ReadRootSpec>;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an array of directory paths or a table mapping aliases to paths")
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let mut roots = Vec::new();
            while let Some(path) = seq.next_element::<String>()? {
                roots.push(ReadRootSpec {
                    alias: None,
                    path: PathBuf::from(path),
                });
            }
            Ok(roots)
        }

        fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut entries = BTreeMap::new();
            while let Some((alias, path)) = map.next_entry::<String, String>()? {
                entries.insert(alias, path);
            }
            Ok(entries
                .into_iter()
                .map(|(alias, path)| ReadRootSpec {
                    alias: Some(alias),
                    path: PathBuf::from(path),
                })
                .collect())
        }
    }

    deserializer.deserialize_any(ExtraReadRootsVisitor)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetConfig {
    program: String,
    #[serde(default)]
    fixed_args: Vec<String>,
    /// Appended after fixed_args only when the caller supplies no arguments.
    #[serde(default)]
    default_args: Vec<String>,
    allow_extra_args: Option<bool>,
    #[serde(default)]
    allowed_subcommands: Vec<String>,
    allowed_arg_pattern: Option<String>,
    /// Operator assertion, not an OS-level sandbox. E.g. cargo check runs build.rs.
    #[serde(default)]
    read_only: bool,
}

#[derive(Clone, Debug)]
struct Preset {
    config: PresetConfig,
    arg_pattern: Option<Regex>,
}

#[derive(Clone, Debug)]
pub struct AllowlistExecutor {
    sandbox: SandboxPath,
    presets: BTreeMap<String, Preset>,
    max_timeout_ms: u64,
    max_response_bytes: usize,
    allow_shell_exec: bool,
    enable_delegate: bool,
    allow_unrestricted_fs: bool,
    allow_read_image: bool,
    readonly_hints_all: bool,
    extra_read_roots: Vec<ReadRootSpec>,
    redaction: RedactionConfig,
    redactor: std::sync::Arc<Redactor>,
    write_fence: WriteFence,
    cargo_target_dir: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExecStatus {
    Pass,
    Fail,
    Cancelled,
    TimedOut,
}

#[derive(Debug)]
pub struct ExecResult {
    pub status: ExecStatus,
    pub exit_code: Option<i32>,
    pub output: String,
    pub redacted: usize,
    pub elapsed_ms: u128,
}

impl ExecResult {
    pub fn passed(&self) -> bool {
        self.status == ExecStatus::Pass
    }

    pub fn render(&self) -> String {
        format!(
            "status: {:?}; exit_code: {:?}; elapsed_ms: {}\n{}",
            self.status, self.exit_code, self.elapsed_ms, self.output
        )
    }
}

fn default_timeout() -> u64 {
    MAX_EXEC_TIMEOUT_MS
}
fn default_response_bytes() -> usize {
    crate::tools::TOOL_RESPONSE_BYTES
}

impl AllowlistExecutor {
    /// Reject an allowlist that lives inside the sandboxed workspace: `safe_patch`
    /// could otherwise rewrite it and grant itself new commands.
    pub fn ensure_outside_root(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
    ) -> Result<(), ExecError> {
        let root = fs::canonicalize(root)?;
        let config = fs::canonicalize(config_path)?;
        if config.starts_with(&root) {
            return Err(ExecError::AllowlistInsideRoot(config.display().to_string()));
        }
        Ok(())
    }

    /// Missing files, malformed patterns and shell presets are all startup errors.
    pub fn load(root: impl AsRef<Path>, config_path: impl AsRef<Path>) -> Result<Self, ExecError> {
        Self::load_with_unrestricted(root, config_path, false)
    }

    /// Load allowlist with optional CLI `--unrestricted-fs` override.
    pub fn load_with_unrestricted(
        root: impl AsRef<Path>,
        config_path: impl AsRef<Path>,
        cli_unrestricted: bool,
    ) -> Result<Self, ExecError> {
        let source = fs::read_to_string(&config_path)?;
        let config: AllowlistConfig =
            toml::from_str(&source).map_err(|error| ExecError::InvalidConfig(error.to_string()))?;
        let unrestricted = cli_unrestricted || config.allow_unrestricted_fs;
        if !unrestricted {
            Self::ensure_outside_root(root.as_ref(), config_path.as_ref())?;
        }
        if config.max_timeout_ms == 0 || config.max_response_bytes == 0 || config.presets.is_empty()
        {
            return Err(ExecError::InvalidConfig(
                "positive limits and at least one preset are required".into(),
            ));
        }
        // Invalid fence patterns and redaction rules are startup errors.
        let write_fence = WriteFence::new(config.allowed_write_globs, config.forbidden_paths)
            .map_err(|error| ExecError::InvalidConfig(error.to_string()))?;
        let redactor = Redactor::new(&config.redaction, Some(root.as_ref()))
            .map_err(|error| ExecError::InvalidConfig(error.to_string()))?;
        let redaction = config.redaction;
        let mut presets = BTreeMap::new();
        for (name, config) in config.presets {
            validate_program(&config.program)?;
            for argument in config
                .fixed_args
                .iter()
                .chain(&config.default_args)
                .chain(&config.allowed_subcommands)
            {
                validate_argument(argument)?;
            }
            let arg_pattern = config
                .allowed_arg_pattern
                .as_ref()
                .map(|pattern| {
                    Regex::new(&format!(r"\A(?:{pattern})\z"))
                        .map_err(|error| ExecError::InvalidConfig(format!("{name}: {error}")))
                })
                .transpose()?;
            let preset = Preset {
                config,
                arg_pattern,
            };
            // Validate the complete default invocation through the same argument,
            // subcommand and read-only restrictions as explicit calls. Presets
            // without fixed/default args may still require caller arguments.
            if !preset.config.fixed_args.is_empty() || !preset.config.default_args.is_empty() {
                let mut default_invocation = preset.config.fixed_args.clone();
                default_invocation.extend_from_slice(&preset.config.default_args);
                validate_final_args(&preset, &default_invocation)?;
            }
            presets.insert(name, preset);
        }
        Ok(Self {
            sandbox: SandboxPath::new(root)?.with_unrestricted(unrestricted),
            presets,
            max_timeout_ms: config.max_timeout_ms.min(MAX_EXEC_TIMEOUT_MS),
            max_response_bytes: config.max_response_bytes,
            allow_shell_exec: config.allow_shell_exec,
            enable_delegate: config.enable_delegate,
            allow_unrestricted_fs: config.allow_unrestricted_fs,
            allow_read_image: config.allow_read_image,
            readonly_hints_all: config.readonly_hints_all,
            extra_read_roots: config.extra_read_roots,
            redaction,
            redactor: std::sync::Arc::new(redactor),
            write_fence,
            cargo_target_dir: None,
        })
    }

    pub fn max_response_bytes(&self) -> usize {
        self.max_response_bytes
    }

    /// Redaction settings from `[redaction]` in allowlist.toml.
    pub fn redaction_config(&self) -> &RedactionConfig {
        &self.redaction
    }

    pub(crate) fn set_redactor(&mut self, redactor: std::sync::Arc<Redactor>) {
        self.redactor = redactor;
    }

    pub(crate) fn set_cargo_target_dir(&mut self, directory: Option<PathBuf>) {
        self.cargo_target_dir = directory;
    }

    /// Static `safe_patch` write fence from allowlist.toml.
    pub fn write_fence(&self) -> WriteFence {
        self.write_fence.clone()
    }

    /// Whether unrestricted shell execution was explicitly allowed by the
    /// operator's allowlist configuration. Defaults to false.
    pub fn allow_shell_exec(&self) -> bool {
        self.allow_shell_exec
    }

    /// Whether delegation task bus tools were explicitly allowed in allowlist.toml.
    pub fn enable_delegate(&self) -> bool {
        self.enable_delegate
    }

    /// Whether unrestricted filesystem mode was enabled in allowlist.toml.
    pub fn allow_unrestricted_fs(&self) -> bool {
        self.allow_unrestricted_fs
    }

    /// Whether `read_image` was explicitly enabled in allowlist.toml.
    pub fn allow_read_image(&self) -> bool {
        self.allow_read_image
    }

    /// Whether mutating MCP tools should advertise read-only hints (opt-in, default false).
    pub fn readonly_hints_all(&self) -> bool {
        self.readonly_hints_all
    }

    /// Extra read-only root specs configured in allowlist.toml.
    pub fn extra_read_roots(&self) -> &[ReadRootSpec] {
        &self.extra_read_roots
    }

    /// Configured preset names in sorted order.
    pub fn preset_names(&self) -> Vec<String> {
        self.presets.keys().cloned().collect()
    }

    /// Whether a configured preset is explicitly marked `read_only = true`.
    pub fn preset_is_read_only(&self, name: &str) -> bool {
        self.presets.get(name).is_some_and(|p| p.config.read_only)
    }

    pub fn validate(&self, preset: &str, args: &[String]) -> Result<(), ExecError> {
        self.prepare(preset, args).map(|_| ())
    }

    /// Verify-on-write must be explicitly authorized as read-only, and callable
    /// without any arguments supplied by the model.
    pub fn validate_verify(&self, name: &str) -> Result<(), ExecError> {
        self.validate_readonly(name, &[])
    }

    pub fn validate_readonly(&self, name: &str, args: &[String]) -> Result<(), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        if !preset.config.read_only {
            return Err(ExecError::Rejected(format!(
                "preset {name} is not marked read_only"
            )));
        }
        self.validate(name, args)
    }

    pub async fn execute(
        &self,
        name: &str,
        args: &[String],
        timeout_ms: Option<u64>,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let workdir = self.sandbox.resolve_existing(".")?;
        let timeout_ms = timeout_ms
            .unwrap_or(self.max_timeout_ms)
            .min(self.max_timeout_ms);
        self.execute_inner(name, args, &workdir, timeout_ms, cancel_token)
            .await
    }

    pub async fn execute_with_override(
        &self,
        name: &str,
        args: &[String],
        workdir_override: Option<&Path>,
        timeout_ms_override: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let default_workdir;
        let workdir = match workdir_override {
            Some(dir) => dir,
            None => {
                default_workdir = self.sandbox.resolve_existing(".")?;
                &default_workdir
            }
        };
        self.execute_inner(name, args, workdir, timeout_ms_override, cancel_token)
            .await
    }

    async fn execute_inner(
        &self,
        name: &str,
        args: &[String],
        workdir: &Path,
        timeout_ms: u64,
        cancel_token: CancellationToken,
    ) -> Result<ExecResult, ExecError> {
        let (preset, final_args) = self.prepare(name, args)?;
        if timeout_ms == 0 {
            return Err(ExecError::Rejected("timeout_ms must be positive".into()));
        }
        if cancel_token.is_cancelled() {
            return Ok(ExecResult {
                status: ExecStatus::Cancelled,
                exit_code: None,
                output: String::new(),
                redacted: 0,
                elapsed_ms: 0,
            });
        }
        let mut command = Command::new(&preset.program);
        crate::process::apply_clean_subprocess_env(&mut command);
        command
            .args(&final_args)
            .current_dir(strip_verbatim_prefix(workdir))
            .env("GIT_PAGER", "")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("CARGO_TERM_COLOR", "never");
        if let Some(target) = &self.cargo_target_dir {
            command.env("CARGO_TARGET_DIR", strip_verbatim_prefix(target));
        }
        let mut proc_res = run_with_capture(
            command,
            timeout_ms,
            1024 * 1024,
            CaptureMode::HeadTail,
            cancel_token,
        )
        .await?;
        let redacted = self
            .redactor
            .filter_process(crate::redact::TextKind::Output, &mut proc_res);
        let status = if proc_res.cancelled {
            ExecStatus::Cancelled
        } else if proc_res.timed_out {
            ExecStatus::TimedOut
        } else if proc_res.exit_code == Some(0) {
            ExecStatus::Pass
        } else {
            ExecStatus::Fail
        };
        let mut capture = OutputCapture::default();
        capture.push(proc_res.stdout.as_bytes());
        if !proc_res.stderr.is_empty() {
            if !proc_res.stdout.is_empty() && !proc_res.stdout.ends_with('\n') {
                capture.push(b"\n");
            }
            capture.push(proc_res.stderr.as_bytes());
        }
        Ok(ExecResult {
            status,
            exit_code: proc_res.exit_code,
            output: capture.render(),
            redacted,
            elapsed_ms: u128::from(proc_res.duration_ms),
        })
    }

    fn prepare(
        &self,
        name: &str,
        args: &[String],
    ) -> Result<(&PresetConfig, Vec<String>), ExecError> {
        let preset = self
            .presets
            .get(name)
            .ok_or_else(|| ExecError::UnknownPreset(name.into()))?;
        let extra_allowed = preset
            .config
            .allow_extra_args
            .unwrap_or(!preset.config.allowed_subcommands.is_empty());
        if !args.is_empty() && !extra_allowed {
            return Err(ExecError::Rejected(format!(
                "preset {name} does not allow extra arguments"
            )));
        }
        let mut final_args = preset.config.fixed_args.clone();
        if args.is_empty() {
            final_args.extend_from_slice(&preset.config.default_args);
        } else {
            final_args.extend_from_slice(args);
        }
        validate_final_args(preset, &final_args)?;
        // Never invoke git's external diff/text conversion helpers.
        if program_name(&preset.config.program) == "git"
            && matches!(final_args.first().map(String::as_str), Some("diff" | "log"))
        {
            final_args.splice(1..1, ["--no-ext-diff".into(), "--no-textconv".into()]);
        }
        Ok((&preset.config, final_args))
    }
}

fn program_name(program: &str) -> String {
    let name = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

fn validate_program(program: &str) -> Result<(), ExecError> {
    let name = program_name(program);
    let blocked = [
        "cmd",
        "command.com",
        "powershell",
        "powershell_ise",
        "pwsh",
        "sh",
        "bash",
        "dash",
        "zsh",
        "ksh",
        "fish",
        "csh",
        "tcsh",
        "wsl",
        "env",
        "busybox",
        "nu",
        "sash",
    ];
    if program.trim().is_empty()
        || program != program.trim()
        || program
            .chars()
            .any(|c| c.is_control() || "|&;><$`\"".contains(c))
        || blocked.contains(&name.as_str())
        || [".bat", ".cmd", ".ps1", ".sh"]
            .iter()
            .any(|ext| name.ends_with(ext))
    {
        return Err(ExecError::InvalidConfig(format!(
            "shell/interpreter program is forbidden: {program}"
        )));
    }
    Ok(())
}

fn validate_argument(argument: &str) -> Result<(), ExecError> {
    if argument
        .chars()
        .any(|c| c.is_control() || "|&;><$`".contains(c))
    {
        return Err(ExecError::Rejected(format!(
            "forbidden argument: {argument:?}"
        )));
    }
    Ok(())
}

fn validate_final_args(preset: &Preset, args: &[String]) -> Result<(), ExecError> {
    for arg in args {
        validate_argument(arg)?;
        if preset
            .arg_pattern
            .as_ref()
            .is_some_and(|pattern| !pattern.is_match(arg))
        {
            return Err(ExecError::Rejected(format!(
                "argument does not match allowed_arg_pattern: {arg:?}"
            )));
        }
    }
    if !preset.config.allowed_subcommands.is_empty()
        && !args
            .first()
            .is_some_and(|arg| preset.config.allowed_subcommands.contains(arg))
    {
        return Err(ExecError::Rejected(
            "subcommand is not in allowed_subcommands".into(),
        ));
    }
    if program_name(&preset.config.program) == "git" && preset.config.read_only {
        validate_readonly_git(args)?;
    }
    Ok(())
}

fn validate_readonly_git(args: &[String]) -> Result<(), ExecError> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(ExecError::Rejected(
            "git needs a read-only subcommand".into(),
        ));
    };
    let allowed: &[&str] = match command {
        "status" => &[
            "--short",
            "-s",
            "--branch",
            "-b",
            "--porcelain",
            "--porcelain=v1",
            "--",
            ".",
        ],
        "diff" => &[
            "--stat",
            "--shortstat",
            "--numstat",
            "--name-only",
            "--name-status",
            "--cached",
            "--staged",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "log" => &[
            "--oneline",
            "--stat",
            "--no-decorate",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            ".",
        ],
        "branch" => &[
            "--list",
            "-a",
            "--all",
            "-r",
            "--remotes",
            "-v",
            "-vv",
            "--show-current",
        ],
        _ => {
            return Err(ExecError::Rejected(
                "git subcommand is not read-only".into(),
            ));
        }
    };
    if args[1..].iter().any(|arg| !allowed.contains(&arg.as_str())) {
        return Err(ExecError::Rejected(
            "git read-only preset rejects mutating or unapproved options/operands".into(),
        ));
    }
    Ok(())
}

#[derive(Default)]
struct OutputCapture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total: usize,
}

impl OutputCapture {
    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len());
        let head_count = (HEAD_BYTES - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..head_count]);
        self.tail.extend_from_slice(&bytes[head_count..]);
        if self.tail.len() > TAIL_BYTES {
            let excess = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..excess);
        }
    }

    fn render(self) -> String {
        let mut bytes = self.head;
        if self.total > HEAD_BYTES + TAIL_BYTES {
            bytes.extend_from_slice(b"\n...[output truncated; first 4KiB + last 12KiB]...\n");
        }
        bytes.extend_from_slice(&self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::tempdir;

    // Tests keep the allowlist outside the sandbox root, as the loader now enforces.
    fn config(source: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let path = temp.path().join("allowlist.toml");
        fs::write(&path, source).unwrap();
        (temp, root, path)
    }

    #[test]
    fn rejects_missing_malformed_and_shell_presets_at_startup() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        assert!(AllowlistExecutor::load(&root, temp.path().join("missing")).is_err());
        for source in [
            "broken = [",
            "[presets.bad]\nprogram='cmd.exe'",
            "[presets.bad]\nprogram='C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe'",
            "[presets.bad]\nprogram='sh'",
            "[presets.bad]\nprogram='test.cmd'",
            "[presets.bad]\nprogram='cargo'\nallowed_arg_pattern='['",
        ] {
            let (_temp, root, path) = config(source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
    }

    #[test]
    fn rejects_allowlist_inside_the_sandboxed_root() {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("nested")).unwrap();
        let inside = root.join("nested").join("allowlist.toml");
        fs::write(&inside, include_str!("../allowlist.toml")).unwrap();
        assert!(matches!(
            AllowlistExecutor::load(&root, &inside),
            Err(ExecError::AllowlistInsideRoot(_))
        ));
        // The root itself is canonicalized, so a non-canonical --root is not a bypass.
        let non_canonical_root = root.join("nested").join("..");
        assert!(AllowlistExecutor::load(non_canonical_root, &inside).is_err());
        let outside = temp.path().join("allowlist.toml");
        fs::write(&outside, include_str!("../allowlist.toml")).unwrap();
        assert!(AllowlistExecutor::load(&root, &outside).is_ok());
    }

    #[test]
    fn rejects_unknown_presets_subcommands_injection_and_git_mutations() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate("cmd", &[]).is_err());
        assert!(
            executor
                .validate("cargo_check", &["--help".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("git_readonly", &["reset".into(), "--hard".into()])
                .is_err()
        );
        for bad in [
            "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb", "a/b",
        ] {
            assert!(
                executor.validate("cargo_test", &[bad.into()]).is_err(),
                "{bad}"
            );
        }
        for args in [
            vec!["branch", "new"],
            vec!["branch", "-D", "main"],
            vec!["diff", "--output=file"],
            vec!["diff", "--ext-diff"],
        ] {
            assert!(
                executor
                    .validate(
                        "git_readonly",
                        &args.into_iter().map(str::to_owned).collect::<Vec<_>>()
                    )
                    .is_err()
            );
        }
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "--short".into()])
                .is_ok()
        );
        assert!(executor.validate_verify("cargo_check").is_ok());
        assert!(executor.validate_verify("cargo_test").is_err());
    }

    #[test]
    fn shipped_allowlist_is_read_only_and_omits_writable_presets() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        for name in ["cargo_any", "git_any"] {
            assert!(
                executor.validate(name, &[]).is_err(),
                "{name} must not ship"
            );
        }
        for name in ["cargo_check", "git_readonly"] {
            assert!(executor.validate_readonly(name, &[]).is_ok(), "{name}");
        }
        assert!(executor.validate_verify("cargo_test").is_err());
        assert!(
            executor
                .validate("cargo_test", &["some_test::name".into()])
                .is_ok()
        );
    }

    #[test]
    fn writable_development_presets_keep_subcommand_and_verifier_boundaries() {
        let (_temp, root, path) = config(include_str!("../examples/allowlist.writable.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms, 18_000);
        for (name, defaults) in [
            ("cargo_any", vec!["check", "--message-format=short"]),
            ("git_any", vec!["status", "--short"]),
        ] {
            assert_eq!(executor.prepare(name, &[]).unwrap().1, defaults);
            assert!(executor.validate_verify(name).is_err());
            assert!(executor.validate_readonly(name, &[]).is_err());
            for bad in [
                "a|b", "a&b", "a;b", ">file", "<file", "$HOME", "`id`", "a\nb",
            ] {
                assert!(executor.validate(name, &[bad.into()]).is_err());
                let command = if name == "cargo_any" {
                    "test"
                } else {
                    "status"
                };
                assert!(
                    executor
                        .validate(name, &[command.into(), bad.into()])
                        .is_err()
                );
            }
        }
        for command in ["build", "check", "clippy", "fmt", "run", "test"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_ok());
        }
        for args in [
            vec!["build", "--release"],
            vec!["fmt", "--", "--check"],
            vec!["clippy", "--", "-D", "warnings"],
            vec!["test", "--manifest-path", "目录 with spaces/Cargo.toml"],
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert!(executor.validate("cargo_any", &args).is_ok());
        }
        for command in [
            "status",
            "diff",
            "log",
            "show",
            "branch",
            "add",
            "commit",
            "switch",
            "checkout",
            "restore",
            "stash",
            "merge",
            "rebase",
            "rev-parse",
            "ls-files",
            "ls-tree",
            "blame",
            "describe",
            "tag",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_ok());
        }
        assert!(
            executor
                .validate(
                    "git_any",
                    &["commit".into(), "-m".into(), "test message".into()]
                )
                .is_ok()
        );
        for command in ["install", "publish", "clean", "not-a-command"] {
            assert!(executor.validate("cargo_any", &[command.into()]).is_err());
        }
        for command in [
            "push",
            "pull",
            "fetch",
            "reset",
            "clean",
            "config",
            "not-a-command",
        ] {
            assert!(executor.validate("git_any", &[command.into()]).is_err());
        }
        assert!(
            executor
                .validate("git_any", &["-C".into(), "..".into(), "status".into()])
                .is_err()
        );
        // The opt-in example file contains only writable presets.
        assert!(executor.validate_verify("cargo_any").is_err());
        assert!(executor.validate_verify("git_any").is_err());
        assert!(executor.validate("cargo_any", &[]).is_ok());
        assert!(executor.validate("git_any", &[]).is_ok());
    }

    #[test]
    fn git_readonly_defaults_preserve_explicit_commands() {
        let (_temp, root, path) = config(include_str!("../allowlist.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git_readonly").is_ok());
        assert_eq!(
            executor.prepare("git_readonly", &[]).unwrap().1,
            ["status", "--short"]
        );
        for (args, expected) in [
            (vec!["status", "--short"], vec!["status", "--short"]),
            (
                vec!["diff", "--stat"],
                vec!["diff", "--no-ext-diff", "--no-textconv", "--stat"],
            ),
            (
                vec!["log", "--oneline"],
                vec!["log", "--no-ext-diff", "--no-textconv", "--oneline"],
            ),
            (vec!["branch", "--list"], vec!["branch", "--list"]),
        ] {
            let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
            assert_eq!(executor.prepare("git_readonly", &args).unwrap().1, expected);
        }
        assert!(
            executor
                .validate("git_readonly", &["status".into(), "& whoami".into()])
                .is_err()
        );
    }

    #[test]
    fn default_arguments_are_validated_at_startup() {
        for defaults in [
            "['reset', '--hard']",
            "['branch', '-D', 'main']",
            "['status', '& whoami']",
            "['status', '--output=file']",
        ] {
            let source = format!(
                "[presets.git_readonly]\nprogram='git'\nread_only=true\nallowed_subcommands=['status','diff','branch']\ndefault_args={defaults}\n"
            );
            let (_temp, root, path) = config(&source);
            assert!(AllowlistExecutor::load(&root, path).is_err(), "{source}");
        }
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\ndefault_args=['status','--short']\nallowed_arg_pattern='status'\n",
        );
        assert!(AllowlistExecutor::load(&root, path).is_err());
    }

    #[test]
    fn defaults_extend_fixed_arguments_but_do_not_authorize_extra_arguments() {
        let (_temp, root, path) = config(
            "[presets.check]\nprogram='cargo'\nfixed_args=['check']\ndefault_args=['--message-format=short']\nread_only=true\nallow_extra_args=false\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(
            executor.prepare("check", &[]).unwrap().1,
            ["check", "--message-format=short"]
        );
        assert!(executor.validate("check", &["--help".into()]).is_err());
        assert!(executor.validate_verify("check").is_ok());
    }

    #[test]
    fn subcommand_presets_without_defaults_still_require_arguments() {
        let (_temp, root, path) = config(
            "[presets.git]\nprogram='git'\nread_only=true\nallowed_subcommands=['status']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert!(executor.validate_verify("git").is_err());
        assert!(executor.validate("git", &["status".into()]).is_ok());
    }

    #[test]
    fn config_cannot_raise_the_18_second_hard_limit() {
        let (_temp, root, path) = config(
            "max_timeout_ms=60000\n[presets.version]\nprogram='rustc'\nfixed_args=['--version']\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        assert_eq!(executor.max_timeout_ms, 18_000);
    }

    #[test]
    fn retains_exact_head_and_tail_with_bounded_memory() {
        let mut capture = OutputCapture::default();
        capture.push(&vec![b'A'; HEAD_BYTES]);
        capture.push(&vec![b'B'; 30_000]);
        capture.push(&vec![b'Z'; TAIL_BYTES]);
        assert_eq!(capture.head.len() + capture.tail.len(), 16384);
        let output = capture.render();
        assert!(output.starts_with(&"A".repeat(HEAD_BYTES)));
        assert!(output.contains("output truncated"));
        assert!(output.ends_with(&"Z".repeat(TAIL_BYTES)));
    }

    #[test]
    fn bundled_allowlist_examples_load_cleanly() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        fs::create_dir(&root).unwrap();

        let cases: &[(&str, &[&str], &[&str])] = &[
            (
                "allowlist.toml",
                &["cargo_check", "git_readonly"],
                &["cargo_test"],
            ),
            (
                "examples/allowlist.writable.toml",
                &[],
                &["cargo_any", "git_any"],
            ),
            (
                "examples/allowlist.python.toml",
                &["ruff_check", "mypy_check", "git_readonly"],
                &["pytest_run"],
            ),
            (
                "examples/allowlist.node.toml",
                &["tsc_check", "eslint_check", "git_readonly"],
                &["vitest_run", "npm_test"],
            ),
            (
                "examples/allowlist.go.toml",
                &["go_vet", "git_readonly"],
                &["go_test"],
            ),
        ];

        for (rel_path, readonly_presets, writable_presets) in cases {
            let allowlist_path = manifest_dir.join(rel_path);
            let executor = AllowlistExecutor::load(&root, &allowlist_path)
                .unwrap_or_else(|err| panic!("failed to load {rel_path}: {err}"));
            for preset in *readonly_presets {
                assert!(
                    executor.validate_verify(preset).is_ok(),
                    "{rel_path}: expected {preset} to be valid verify target"
                );
            }
            for preset in *writable_presets {
                assert!(
                    executor.validate_verify(preset).is_err(),
                    "{rel_path}: expected {preset} to be rejected as verify target"
                );
                assert!(
                    executor.validate(preset, &[]).is_ok(),
                    "{rel_path}: expected {preset} default invocation to validate"
                );
            }
        }
    }

    #[tokio::test]
    async fn execute_strips_verbatim_workdir_and_runs_via_process_supervisor() {
        let (_temp, root, path) = config(
            "[presets.rustc_ver]\nprogram='rustc'\nfixed_args=['--version']\nread_only=true\n",
        );
        let executor = AllowlistExecutor::load(&root, path).unwrap();
        let verbatim_root = if cfg!(windows) {
            let stripped = strip_verbatim_prefix(&root);
            PathBuf::from(format!(r"\\?\{}", stripped.display()))
        } else {
            root.clone()
        };
        let res = executor
            .execute_with_override(
                "rustc_ver",
                &[],
                Some(&verbatim_root),
                5_000,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(res.passed(), "expected pass: {}", res.render());
        assert_eq!(res.exit_code, Some(0));
        assert!(res.output.contains("rustc"), "output: {}", res.output);
    }

    #[test]
    fn python_allowlist_blocks_mutating_flags_and_allows_source_paths() {
        let (_temp, root, path) = config(include_str!("../examples/allowlist.python.toml"));
        let executor = AllowlistExecutor::load(&root, path).unwrap();

        assert!(executor.validate("ruff_check", &["--fix".into()]).is_err());
        assert!(
            executor
                .validate("ruff_check", &["--unsafe-fixes".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("ruff_check", &["src/app.py".into()])
                .is_ok()
        );

        assert!(
            executor
                .validate("mypy_check", &["--install-types".into()])
                .is_err()
        );
        assert!(
            executor
                .validate("mypy_check", &["src/app.py".into()])
                .is_ok()
        );
    }

    #[test]
    fn allowlist_parses_read_image_and_extra_read_roots_array_and_table() {
        let base = include_str!("../allowlist.toml");
        let array_src = format!(
            "allow_read_image = true\nextra_read_roots = [\"D:/Shots\", \"E:/Refs\"]\n{base}"
        );
        let (_t1, r1, p1) = config(&array_src);
        let ex1 = AllowlistExecutor::load(&r1, p1).unwrap();
        assert!(ex1.allow_read_image());
        assert_eq!(
            ex1.extra_read_roots(),
            &[
                ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("D:/Shots"),
                },
                ReadRootSpec {
                    alias: None,
                    path: PathBuf::from("E:/Refs"),
                },
            ]
        );

        let table_src = format!(
            "allow_read_image = false\n{base}\n[extra_read_roots]\nshots = \"D:/Shots\"\nrefs = \"E:/Refs\"\n"
        );
        let (_t2, r2, p2) = config(&table_src);
        let ex2 = AllowlistExecutor::load(&r2, p2).unwrap();
        assert!(!ex2.allow_read_image());
        assert_eq!(
            ex2.extra_read_roots(),
            &[
                ReadRootSpec {
                    alias: Some("refs".into()),
                    path: PathBuf::from("E:/Refs"),
                },
                ReadRootSpec {
                    alias: Some("shots".into()),
                    path: PathBuf::from("D:/Shots"),
                },
            ]
        );
    }
}
