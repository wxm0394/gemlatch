//! Supervised process execution, not an OS/filesystem sandbox.
//!
//! Both streams are drained concurrently and continuously, including after the
//! immediate process exits. The deadline covers waiting *and* pipe EOF. Dropping
//! this future (including task abort) kills the supervised tree via an RAII guard.
//! Windows creates the process suspended, assigns a non-breakaway Job Object,
//! then resumes its initial thread; inability to supervise is an error. Unix
//! uses a new process group (a deliberately daemonizing program can escape it).
//!
//! `max_bytes` is a **per-stream raw-byte** retention budget. `HeadTail` keeps
//! up to 8 KiB at the front and the remaining budget at the back (64 KiB means
//! 8 KiB + 56 KiB); an omission marker is extra. `Prefix` keeps only the first
//! `max_bytes`, without a marker, for machine-consumed output such as git diff.
//! UTF-8 cut points move inward; malformed bytes elsewhere are decoded lossily.

use std::collections::VecDeque;
use std::io;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const HEAD_BYTES: usize = 8 * 1024;
const CLEANUP_TIMEOUT: Duration = Duration::from_millis(500);

const CLEAN_SUBPROCESS_ENV_KEYS: &[&str] = &[
    // Core OS / locale / terminal
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "LANG",
    "LANGUAGE",
    "TZ",
    "TMPDIR",
    "TMP",
    "TEMP",
    // Windows system essentials
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "PATHEXT",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    "COMMONPROGRAMFILES",
    "PROGRAMDATA",
    "NUMBER_OF_PROCESSORS",
    "PROCESSOR_ARCHITECTURE",
    "OS",
    "SYSTEMDRIVE",
    // Developer toolchains
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "CARGO_TERM_COLOR",
    "RUSTUP_HOME",
    "RUSTUP_TOOLCHAIN",
    "RUSTFLAGS",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "GOROOT",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONPATH",
    "PYTHONDONTWRITEBYTECODE",
    "PYTHONUTF8",
    "PYTHONIOENCODING",
    "NODE_ENV",
    "NVM_DIR",
    "PNPM_HOME",
    "JAVA_HOME",
    "CC",
    "CXX",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "PKG_CONFIG_PATH",
    "CMAKE_PREFIX_PATH",
    // Desktop / XDG runtime
    "XDG_RUNTIME_DIR",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    // Proxy & CA bundle settings (matched case-insensitively so both http_proxy and HTTP_PROXY pass)
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
    // Non-secret Git settings
    "GIT_TERMINAL_PROMPT",
    "GIT_PAGER",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
];

/// Return whether an environment variable name is safe to forward to a child
/// subprocess (`scoped_exec` / `shell_exec`).
pub fn is_allowed_subprocess_env_key(key: &str, extra_passthrough: &[String]) -> bool {
    if CLEAN_SUBPROCESS_ENV_KEYS
        .iter()
        .any(|allowed| key.eq_ignore_ascii_case(allowed))
    {
        return true;
    }
    if key.len() >= 3 && key[..3].eq_ignore_ascii_case("LC_") {
        return true;
    }
    extra_passthrough
        .iter()
        .any(|extra| !extra.is_empty() && key.eq_ignore_ascii_case(extra))
}

/// Clear inherited environment variables on `command` and forward only the
/// explicit safe allowlist (plus any comma-separated variable names listed in
/// `GEMLATCH_PASSTHROUGH_ENV`), preventing cloud credentials, API tokens, and
/// `SSH_AUTH_SOCK` from leaking into `scoped_exec` / `shell_exec` subprocesses.
fn parse_inherit_env_flag(raw: Option<&str>) -> bool {
    raw.map(str::trim).is_some_and(|v| {
        v == "1"
            || v.eq_ignore_ascii_case("true")
            || v.eq_ignore_ascii_case("yes")
            || v.eq_ignore_ascii_case("on")
    })
}

/// Return whether `GEMLATCH_INHERIT_ENV` escape hatch is enabled (full parent
/// environment inheritance for troubleshooting).
pub fn subprocess_env_inherit_enabled() -> bool {
    parse_inherit_env_flag(std::env::var("GEMLATCH_INHERIT_ENV").ok().as_deref())
}

pub fn apply_clean_subprocess_env(command: &mut Command) {
    if subprocess_env_inherit_enabled() {
        return;
    }
    let extra: Vec<String> = std::env::var("GEMLATCH_PASSTHROUGH_ENV")
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    command.env_clear();
    for (key, value) in std::env::vars_os() {
        if let Some(key_str) = key.to_str()
            && is_allowed_subprocess_env_key(key_str, &extra)
        {
            command.env(key, value);
        }
    }
}

pub fn background_git() -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let mut command = std::process::Command::new("git");
        command.creation_flags(CREATE_NO_WINDOW);
        command
    }
    #[cfg(not(windows))]
    std::process::Command::new("git")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureMode {
    #[default]
    HeadTail,
    Prefix,
}

#[derive(Debug, Serialize)]
pub struct ProcessResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Raw bytes actually read, before UTF-8 decoding or truncation. On forced
    /// termination these do not include bytes a child never managed to write.
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_omitted_bytes: u64,
    pub stderr_omitted_bytes: u64,
}

/// Run with a per-stream head/tail capture budget. Stdin is closed; stdout and
/// stderr are always captured. No shell is implicitly added by this function.
pub async fn run(
    command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    run_with_capture(
        command,
        timeout_ms,
        max_bytes,
        CaptureMode::HeadTail,
        cancel,
    )
    .await
}

/// Like `run`, with an explicit output retention policy. A zero timeout or
/// capture budget is rejected. Unlike shell::execute, this generic runner does
/// not impose the shell-specific 300-second timeout cap.
pub async fn run_with_capture(
    mut command: Command,
    timeout_ms: u64,
    max_bytes: usize,
    capture_mode: CaptureMode,
    cancel: CancellationToken,
) -> io::Result<ProcessResult> {
    if timeout_ms == 0 || max_bytes == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "timeout_ms and max_bytes must be positive",
        ));
    }
    let started = Instant::now();
    let deadline = started
        .checked_add(Duration::from_millis(timeout_ms))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "timeout_ms is too large"))?;
    let mut stdout = Capture::new(max_bytes, capture_mode);
    let mut stderr = Capture::new(max_bytes, capture_mode);
    if cancel.is_cancelled() {
        return Ok(make_result(None, stdout, stderr, started, false, true));
    }

    command
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // There is intentionally no await between spawn and acquiring the guard.
    let (mut child, mut tree) = platform::spawn(&mut command)?;
    let mut stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout pipe"))?;
    let mut stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr pipe"))?;
    let mut status = None;

    enum Completion {
        Finished(io::Result<()>),
        Timeout,
        Cancelled,
    }
    let completion = {
        let execution = async {
            tokio::try_join!(
                wait(&mut child, &mut status),
                drain(&mut stdout_pipe, &mut stdout),
                drain(&mut stderr_pipe, &mut stderr),
            )?;
            Ok(())
        };
        tokio::pin!(execution);
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Completion::Cancelled,
            _ = tokio::time::sleep_until(deadline) => Completion::Timeout,
            result = &mut execution => Completion::Finished(result),
        }
    };

    // Also kill descendants after normal completion, even if they closed their
    // inherited pipes and outlived their parent. Windows closes the job here;
    // Drop does the same if any earlier operation errors or the future is dropped.
    // Cleanup is best effort so a kill failure cannot discard the child's result.
    let _ = tree.terminate();
    let (timed_out, cancelled) = match completion {
        Completion::Finished(result) => {
            result?;
            (false, false)
        }
        reason => {
            // Killing the tree is synchronous; reaping and final pipe draining
            // are bounded separately, never an unbounded wait after the deadline.
            let _ = child.start_kill();
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, async {
                tokio::try_join!(
                    wait(&mut child, &mut status),
                    drain(&mut stdout_pipe, &mut stdout),
                    drain(&mut stderr_pipe, &mut stderr),
                )
            })
            .await;
            (
                matches!(reason, Completion::Timeout),
                matches!(reason, Completion::Cancelled),
            )
        }
    };
    Ok(make_result(
        status, stdout, stderr, started, timed_out, cancelled,
    ))
}

async fn wait(child: &mut Child, status: &mut Option<ExitStatus>) -> io::Result<()> {
    *status = Some(child.wait().await?);
    Ok(())
}

async fn drain(reader: &mut (impl AsyncRead + Unpin), capture: &mut Capture) -> io::Result<()> {
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader.read(&mut buffer).await?;
        if count == 0 {
            return Ok(());
        }
        capture.push(&buffer[..count]);
    }
}

fn make_result(
    status: Option<ExitStatus>,
    stdout: Capture,
    stderr: Capture,
    started: Instant,
    timed_out: bool,
    cancelled: bool,
) -> ProcessResult {
    let stdout_total_bytes = stdout.total;
    let stderr_total_bytes = stderr.total;
    let (stdout, stdout_omitted_bytes) = stdout.finish();
    let (stderr, stderr_omitted_bytes) = stderr.finish();
    ProcessResult {
        exit_code: status.and_then(|status| status.code()),
        stdout,
        stderr,
        duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        timed_out,
        cancelled,
        truncated: stdout_omitted_bytes != 0 || stderr_omitted_bytes != 0,
        stdout_truncated: stdout_omitted_bytes != 0,
        stderr_truncated: stderr_omitted_bytes != 0,
        stdout_total_bytes,
        stderr_total_bytes,
        stdout_omitted_bytes,
        stderr_omitted_bytes,
    }
}

struct Capture {
    mode: CaptureMode,
    head_limit: usize,
    tail_limit: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total: u64,
}

impl Capture {
    fn new(max_bytes: usize, mode: CaptureMode) -> Self {
        let head_limit = match mode {
            CaptureMode::HeadTail => HEAD_BYTES.min(max_bytes),
            CaptureMode::Prefix => max_bytes,
        };
        Self {
            mode,
            head_limit,
            tail_limit: max_bytes - head_limit,
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let count = (self.head_limit - self.head.len()).min(bytes.len());
        self.head.extend_from_slice(&bytes[..count]);
        let bytes = &bytes[count..];
        if self.tail_limit == 0 {
            return;
        }
        if bytes.len() >= self.tail_limit {
            self.tail.clear();
            self.tail.extend(&bytes[bytes.len() - self.tail_limit..]);
        } else {
            let discard = (self.tail.len() + bytes.len()).saturating_sub(self.tail_limit);
            self.tail.drain(..discard);
            self.tail.extend(bytes);
        }
    }

    fn finish(mut self) -> (String, u64) {
        let retained = self.head.len() + self.tail.len();
        if self.total <= retained as u64 {
            // Do not decode a complete character split between the head/tail
            // buffers separately when no truncation actually happened.
            self.head.extend(self.tail);
            return (String::from_utf8_lossy(&self.head).into_owned(), 0);
        }
        let head = &self.head[..utf8_prefix_end(&self.head)];
        let tail = self.tail.make_contiguous();
        let tail_start = tail
            .iter()
            .take_while(|byte| (**byte & 0xc0) == 0x80)
            .count();
        let tail = &tail[tail_start..];
        let omitted = self.total.saturating_sub((head.len() + tail.len()) as u64);
        let mut text = String::from_utf8_lossy(head).into_owned();
        if self.mode == CaptureMode::HeadTail {
            text.push_str(&format!("\n[... {omitted} bytes omitted ...]\n"));
            text.push_str(&String::from_utf8_lossy(tail));
        }
        (text, omitted)
    }
}

/// Strip only an incomplete final UTF-8 sequence, not malformed bytes inside
/// the retained output (those are handled by from_utf8_lossy).
fn utf8_prefix_end(bytes: &[u8]) -> usize {
    let Some(mut start) = bytes.len().checked_sub(1) else {
        return 0;
    };
    while start > 0 && (bytes[start] & 0xc0) == 0x80 {
        start -= 1;
    }
    let width = match bytes[start] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if bytes.len() - start < width {
        start
    } else {
        bytes.len()
    }
}

#[cfg(windows)]
mod platform {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr;

    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_SUSPENDED, OpenThread, ResumeThread, THREAD_SUSPEND_RESUME,
    };

    use super::*;

    pub(super) struct TreeGuard {
        job: Option<OwnedHandle>,
    }

    impl TreeGuard {
        pub(super) fn terminate(&mut self) -> io::Result<()> {
            // KILL_ON_JOB_CLOSE applies even when the root process has exited.
            drop(self.job.take());
            Ok(())
        }
    }

    // OwnedHandle's destructor supplies the kill-on-close RAII semantics even
    // on panic, future drop or task abort; the handle is not inheritable.
    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, TreeGuard)> {
        // SAFETY: null security attributes/name request a new non-inheritable,
        // unnamed job. All Windows handles below are owned exactly once.
        let raw_job = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if raw_job.is_null() {
            return Err(io::Error::last_os_error());
        }
        let job = unsafe { OwnedHandle::from_raw_handle(raw_job) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let configured = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if configured == 0 {
            return Err(io::Error::last_os_error());
        }
        let guard = TreeGuard { job: Some(job) };
        // The primary thread must not execute user code before assignment.
        // Do not request CREATE_NO_WINDOW: it detaches cmd from a console and
        // makes chcp ineffective, leaving redirected built-in output in OEM/ACP.
        command.creation_flags(CREATE_SUSPENDED);
        let child = command.spawn()?;
        let process = child
            .raw_handle()
            .ok_or_else(|| io::Error::other("missing process handle"))?;
        let assigned = unsafe {
            AssignProcessToJobObject(guard.job.as_ref().unwrap().as_raw_handle(), process)
        };
        if assigned == 0 {
            // Child kill_on_drop kills the still-suspended root; no fallback
            // to running an unsupervised process is allowed.
            return Err(io::Error::last_os_error());
        }
        resume_initial_thread(
            child
                .id()
                .ok_or_else(|| io::Error::other("missing process id"))?,
        )?;
        Ok((child, guard))
    }

    fn resume_initial_thread(process_id: u32) -> io::Result<()> {
        // std/tokio deliberately discard CreateProcess's primary thread handle.
        // CREATE_SUSPENDED guarantees that its one initial thread still exists;
        // use documented Toolhelp/OpenThread/ResumeThread APIs to recover it.
        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = unsafe { OwnedHandle::from_raw_handle(snapshot) };
        let mut entry = THREADENTRY32 {
            dwSize: size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = unsafe { Thread32First(snapshot.as_raw_handle(), &mut entry) };
        while found != 0 {
            if entry.th32OwnerProcessID == process_id {
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID) };
                if thread.is_null() {
                    return Err(io::Error::last_os_error());
                }
                let thread = unsafe { OwnedHandle::from_raw_handle(thread) };
                let previous = unsafe { ResumeThread(thread.as_raw_handle()) };
                if previous == u32::MAX {
                    return Err(io::Error::last_os_error());
                }
                if previous != 1 {
                    return Err(io::Error::other("unexpected initial thread suspend count"));
                }
                return Ok(());
            }
            found = unsafe { Thread32Next(snapshot.as_raw_handle(), &mut entry) };
        }
        Err(io::Error::other(
            "could not find suspended process's initial thread",
        ))
    }
}

#[cfg(unix)]
mod platform {
    use super::*;

    pub(super) struct TreeGuard {
        process_group: Option<libc::pid_t>,
    }

    impl TreeGuard {
        pub(super) fn terminate(&mut self) -> io::Result<()> {
            if let Some(group) = self.process_group.take() {
                // SAFETY: a strictly positive child PID names its newly created
                // group. A negative PID sends SIGKILL to the entire group.
                if unsafe { libc::kill(-group, libc::SIGKILL) } == -1 {
                    let error = io::Error::last_os_error();
                    // A group that has exited (ESRCH) or cannot be signaled
                    // (EPERM, possible with Chrome helpers on macOS) is non-fatal.
                    if !is_ignorable_kill_errno(error.raw_os_error()) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        }
    }

    impl Drop for TreeGuard {
        fn drop(&mut self) {
            let _ = self.terminate();
        }
    }

    fn is_ignorable_kill_errno(errno: Option<i32>) -> bool {
        matches!(errno, Some(libc::ESRCH | libc::EPERM))
    }

    pub(super) fn spawn(command: &mut Command) -> io::Result<(Child, TreeGuard)> {
        command.process_group(0);
        let child = command.spawn()?;
        let id = child
            .id()
            .ok_or_else(|| io::Error::other("missing process id"))?;
        let process_group = libc::pid_t::try_from(id)
            .map_err(|_| io::Error::other("process id does not fit pid_t"))?;
        Ok((
            child,
            TreeGuard {
                process_group: Some(process_group),
            },
        ))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn kill_errno_classification() {
            assert!(is_ignorable_kill_errno(Some(libc::ESRCH)));
            assert!(is_ignorable_kill_errno(Some(libc::EPERM)));
            assert!(!is_ignorable_kill_errno(Some(libc::EINVAL)));
            assert!(!is_ignorable_kill_errno(Some(libc::EIO)));
            assert!(!is_ignorable_kill_errno(None));
        }

        #[tokio::test]
        async fn terminate_clears_process_group() {
            let mut command = Command::new("sleep");
            command.arg("30").kill_on_drop(true);
            let (mut child, mut tree) = spawn(&mut command).unwrap();
            assert!(tree.process_group.is_some());

            tree.terminate().unwrap();
            assert_eq!(tree.process_group, None);
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .expect("process group did not terminate")
                .unwrap();
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use super::*;

    pub(super) struct TreeGuard;
    impl TreeGuard {
        pub(super) fn terminate(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    pub(super) fn spawn(_: &mut Command) -> io::Result<(Child, TreeGuard)> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "process tree supervision is unsupported",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_tail_keeps_chinese_utf8_boundaries_and_exact_omission_count() {
        let input = "中文边界🙂".repeat(10_000);
        let mut capture = Capture::new(64 * 1024, CaptureMode::HeadTail);
        for chunk in input.as_bytes().chunks(997) {
            capture.push(chunk);
            assert!(capture.head.len() + capture.tail.len() <= 64 * 1024);
        }
        assert_eq!(capture.total, input.len() as u64);
        let (text, omitted) = capture.finish();
        let (head, rest) = text.split_once("\n[... ").unwrap();
        let (marker, tail) = rest.split_once(" ...]\n").unwrap();
        assert!(input.starts_with(head));
        assert!(input.ends_with(tail));
        assert!(!text.contains('\u{fffd}'));
        assert!(head.len() <= 8192 && tail.len() <= 56 * 1024);
        assert_eq!(omitted, (input.len() - head.len() - tail.len()) as u64);
        assert_eq!(marker, format!("{omitted} bytes omitted"));
    }

    #[test]
    fn prefix_does_not_add_marker_or_split_chinese() {
        let mut capture = Capture::new(8, CaptureMode::Prefix);
        capture.push("中文你好".as_bytes());
        let (text, omitted) = capture.finish();
        assert_eq!(text, "中文");
        assert_eq!(omitted, 6);
    }

    #[test]
    fn untruncated_output_decodes_across_head_tail_and_read_boundaries() {
        let input = format!("{}中文🙂", "a".repeat(8191));
        let mut capture = Capture::new(65536, CaptureMode::HeadTail);
        for byte in input.as_bytes() {
            capture.push(&[*byte]);
        }
        assert_eq!(capture.finish(), (input, 0));
    }

    #[test]
    fn tail_handles_a_single_large_read_and_prefix_stays_bounded() {
        let mut capture = Capture::new(8195, CaptureMode::HeadTail);
        capture.push(&vec![b'a'; 100_000]);
        capture.push(b"xyz");
        assert_eq!(capture.head.len() + capture.tail.len(), 8195);
        let (text, omitted) = capture.finish();
        assert!(text.ends_with("xyz"));
        assert_eq!(omitted, 100_003 - 8195);
        let mut prefix = Capture::new(2, CaptureMode::Prefix);
        prefix.push(b"abcdef");
        assert_eq!(prefix.finish(), ("ab".into(), 4));
    }

    #[tokio::test]
    async fn rejects_zero_limits_before_spawning() {
        for (timeout, bytes) in [(0, 1), (1, 0)] {
            let error = run(
                Command::new("nonexistent-program"),
                timeout,
                bytes,
                CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    #[tokio::test]
    async fn pre_cancel_does_not_spawn() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let result = run(Command::new("nonexistent-program"), 1000, 1, cancel)
            .await
            .unwrap();
        assert!(result.cancelled && !result.timed_out);
        assert_eq!(result.exit_code, None);
        assert!(result.stdout.is_empty());
    }

    #[test]
    fn subprocess_env_allowlist_filters_secrets_and_keeps_toolchain_vars() {
        let extra = vec!["CUSTOM_BUILD_FLAG".to_owned()];
        for allowed in [
            "PATH",
            "HOME",
            "CARGO_TARGET_DIR",
            "LC_ALL",
            "lc_ctype",
            "http_proxy",
            "HTTP_PROXY",
            "https_proxy",
            "HTTPS_PROXY",
            "no_proxy",
            "NO_PROXY",
            "all_proxy",
            "ALL_PROXY",
            "SSL_CERT_FILE",
            "SSL_CERT_DIR",
            "REQUESTS_CA_BUNDLE",
            "CURL_CA_BUNDLE",
            "NODE_EXTRA_CA_CERTS",
            "CUSTOM_BUILD_FLAG",
        ] {
            assert!(
                is_allowed_subprocess_env_key(allowed, &extra),
                "expected {allowed} to be allowed"
            );
        }
        assert!(parse_inherit_env_flag(Some("1")));
        assert!(parse_inherit_env_flag(Some("true")));
        assert!(parse_inherit_env_flag(Some("YES")));
        assert!(!parse_inherit_env_flag(None));
        assert!(!parse_inherit_env_flag(Some("0")));
        assert!(!parse_inherit_env_flag(Some("false")));
        for blocked in [
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "OPENAI_API_KEY",
            "GEMINI_API_KEY",
            "SSH_AUTH_SOCK",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "DATABASE_URL",
        ] {
            assert!(
                !is_allowed_subprocess_env_key(blocked, &extra),
                "expected {blocked} to be blocked"
            );
        }
    }
}
