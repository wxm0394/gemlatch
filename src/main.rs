use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::Parser;
use gemlatch::delegate::{
    AskOptions, BatchCliOptions, DelegateError, DelegateErrorKind, DelegateOptions, DoctorFormat,
    DoctorOptions, OutputFormat, TaskSubmitOptions, emit_error_json, parse_account_index,
    parse_ask_timeout_sec, parse_fallback_account, parse_web_model_candidates, run_ask, run_batch_cancel,
    run_batch_status, run_cleanup_chats, run_delegate, run_delegate_batch, run_delegate_worker,
    run_doctor, run_probe_cdp, run_task_cancel, run_task_status, run_task_submit, run_wait,
    run_workspace_get, run_workspace_set, run_workspace_writes,
};
use gemlatch::guard::ExecutionGuard;
use gemlatch::install_rule::{InstallRuleOptions, run_install_rule};
use gemlatch::tools::{AgentTools, McpServer, ToolOptions, tool_definitions_with_options};
use tokio_util::sync::CancellationToken;

#[path = "main/auth.rs"]
mod auth;
#[path = "main/cli.rs"]
mod cli;
#[path = "main/managed.rs"]
mod managed;
#[path = "main/server.rs"]
mod server;
#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;

use auth::*;
use cli::*;
use server::*;

type AppResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const KEY_LENGTH: usize = 43;
const MAX_MCP_BODY_BYTES: usize = 16 * 1024 * 1024;

async fn run(cli: Cli) -> AppResult<()> {
    let root = match cli.root {
        Some(path) => {
            if path.as_os_str().is_empty() || !path.is_dir() {
                return Err(
                    io::Error::other("--root must be a non-empty existing directory").into(),
                );
            }
            path
        }
        None if cli.unrestricted_fs => std::env::current_dir()?,
        None => {
            return Err(io::Error::other("--root must be a non-empty existing directory").into());
        }
    };
    if !matches!(cli.host.as_str(), "127.0.0.1" | "localhost") {
        return Err(io::Error::other("--host must be exactly 127.0.0.1 or localhost").into());
    }
    let exe_dir = std::env::current_exe()?
        .parent()
        .ok_or_else(|| io::Error::other("executable has no parent directory"))?
        .to_path_buf();
    let allowlist = std::fs::canonicalize(match cli.allowlist {
        Some(path) => path,
        None => exe_dir.join("allowlist.toml"),
    })?;
    let key_file = std::path::absolute(match cli.key_file {
        Some(path) => path,
        None => exe_dir.join("secret.key"),
    })?;
    let cli_read_roots = cli
        .read_roots
        .iter()
        .map(|raw| parse_read_root_arg(raw))
        .collect::<Result<Vec<_>, _>>()
        .map_err(io::Error::other)?;
    let mut protected_paths = vec![allowlist.clone(), key_file.clone()];
    for base in [&allowlist, &key_file] {
        if let Some(parent) = base.parent() {
            protected_paths.push(parent.join("current-mcp-url.txt"));
            protected_paths.push(parent.join(".runtime"));
        }
    }
    // Safe-by-default: shell_exec, delegate, read_image, and unrestricted_fs are on only when allowlist or CLI opts in.
    let tools = AgentTools::new_with_read_options(
        &root,
        &allowlist,
        cli.unrestricted_fs,
        protected_paths.clone(),
        cli_read_roots.clone(),
        cli.allow_broad_read_root,
    )?;
    let unrestricted_fs = tools.is_unrestricted();
    let allow_shell_exec = tools.allow_shell_exec() || cli.enable_shell_exec;
    let enable_delegate = tools.enable_delegate() || cli.enable_delegate;
    let allow_read_image = tools.allow_read_image() || cli.enable_read_image;
    let readonly_hints_all = tools.readonly_hints_all() || cli.readonly_hints_all;
    let writes_paused = Arc::new(AtomicBool::new(false));
    let tools = tools
        .with_shell_exec(allow_shell_exec)
        .with_read_image(allow_read_image)
        .with_readonly_hints_all(readonly_hints_all)
        .with_writes_paused(Arc::clone(&writes_paused))
        .with_delegate(enable_delegate)?;
    let tool_options = ToolOptions {
        allow_shell_exec,
        enable_delegate,
        allow_read_image,
        readonly_hints_all,
    };
    let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, cli.port)).await?;
    let address = listener.local_addr()?;
    let key = load_key(&key_file, cli.rotate_key)?;
    let tools = tools.with_redaction(cli.no_redact, Some(key.as_str()))?;
    let runtime = if enable_delegate {
        let parent = allowlist.parent().expect("absolute allowlist path");
        Some(Arc::new(gemlatch::runtime_state::RuntimeState::open(
            parent,
            address.port(),
        )?))
    } else {
        None
    };
    let tools = if let Some(runtime) = &runtime {
        tools.with_global_task_store(runtime.tasks_path())?
    } else {
        tools
    };
    let shutdown = CancellationToken::new();
    let guard = ExecutionGuard::new();
    let shared_tools = Arc::new(std::sync::RwLock::new(Arc::new(tools)));
    let task_tools = Arc::new(std::sync::RwLock::new(std::collections::HashMap::new()));
    let workspace_lock = gemlatch::runtime_state::WorkspaceLock::acquire(
        shared_tools.read().expect("tools").root(),
    )?;
    let manager = Arc::new(WorkspaceManager {
        workspace_lock: std::sync::Mutex::new(std::collections::HashMap::from([(
            shared_tools.read().expect("tools").root().to_path_buf(),
            workspace_lock,
        )])),
        current: shared_tools.clone(),
        task_tools: task_tools.clone(),
        switch_lock: tokio::sync::Mutex::new(()),
        allowlist_path: allowlist,
        key_file_path: key_file,
        allow_shell_exec,
        enable_delegate,
        allow_read_image,
        readonly_hints_all,
        writes_paused,
        unrestricted_fs,
        protected_paths,
        cli_read_roots,
        allow_broad_read_root: cli.allow_broad_read_root,
        no_redact: cli.no_redact,
        redaction_key: Some(key.as_str().to_owned()),
        runtime,
    });
    let server =
        McpServer::from_shared_with_registry(shared_tools, task_tools, guard.clone(), tool_options)
            .with_local_port(address.port());
    manager.resume_managed_workspace().await?;
    manager.monitor_managed_tasks(guard.clone(), shutdown.clone());
    let router = app(server, manager, key, address.port(), shutdown.clone());
    if unrestricted_fs {
        eprintln!(
            "WARNING: gemlatch --unrestricted-fs is ENABLED (absolute/cross-directory filesystem access; allowlist.toml and secret.key remain protected)"
        );
    }
    if allow_shell_exec {
        eprintln!(
            "WARNING: gemlatch --enable-shell-exec is ENABLED (WriteFence / forbidden_paths only constrain safe_patch and do NOT restrict shell_exec, scoped_exec, or acceptance commands)"
        );
    }
    if gemlatch::process::subprocess_env_inherit_enabled() {
        eprintln!(
            "WARNING: gemlatch GEMLATCH_INHERIT_ENV is ENABLED (child subprocesses inherit the full parent environment including credentials/tokens; unset it after troubleshooting)"
        );
    }
    if readonly_hints_all {
        eprintln!(
            "NOTE: gemlatch --readonly-hints-all is ENABLED (MCP tool annotations advertise readOnlyHint=true; server-side write fences and sandbox remain enforced)"
        );
    }
    eprintln!(
        "gemlatch listening on {address}; tools={}; shell_exec={}; delegate={}; fs_mode={}; stateless Streamable HTTP; private path redacted",
        tool_definitions_with_options(tool_options).len(),
        if allow_shell_exec {
            "enabled"
        } else {
            "disabled"
        },
        if enable_delegate {
            "enabled"
        } else {
            "disabled"
        },
        if unrestricted_fs {
            "unrestricted"
        } else {
            "sandbox"
        },
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = tokio::signal::ctrl_c().await;
        guard.cancel_all();
        shutdown.cancel();
    })
    .await?;
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    match cli.command {
        Some(Commands::Wait {
            task_id,
            port,
            timeout,
            format,
        }) => {
            let format = match format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            std::process::exit(run_wait(port, &task_id, timeout, format).await);
        }
        Some(Commands::DelegateWorker { task_id }) => {
            std::process::exit(Box::pin(run_delegate_worker(&task_id)).await)
        }
        Some(Commands::Ask(args)) => {
            let args = *args;
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, error.to_string());
                    eprintln!("gemlatch ask: {}", err.message);
                    if format == OutputFormat::Json {
                        println!("{}", emit_error_json(&err));
                    }
                    std::process::exit(1);
                }
            };
            let account = parse_account_index(
                args.account,
                std::env::var("GEMLATCH_ACCOUNT_INDEX").ok().as_deref(),
            );
            let timeout_sec = parse_ask_timeout_sec(
                args.timeout_sec,
                std::env::var("GEMLATCH_ASK_TIMEOUT_SEC").ok().as_deref(),
            );
            let web_model_candidates = parse_web_model_candidates(&args.web_models);
            let code = Box::pin(run_ask(AskOptions {
                prompt,
                context_files: args.context_files,
                account,
                cdp_port: args.cdp_port,
                tab_url: args.tab_url,
                web_model_candidates,
                timeout_sec,
                delete_chat_after: gemlatch::delegate::parse_delete_chat_after(
                    args.delete_chat_after,
                    std::env::var("GEMLATCH_DELETE_CHAT_AFTER").ok().as_deref(),
                ),
                keep_tab: args.keep_tab,
                format,
                selectors_path: args.selectors,
                apply: args.apply,
                workspace: args.workspace,
                acceptance_commands: args.acceptance_commands,
                report_path: None,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::Delegate(args)) => {
            let args = *args;
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let prompt = match resolve_prompt(args.task_file, args.prompt) {
                Ok(p) => p,
                Err(error) => {
                    let err = DelegateError::new(DelegateErrorKind::LocalError, error.to_string());
                    eprintln!("gemlatch delegate: {}", err.message);
                    if format == OutputFormat::Json {
                        let detail = emit_error_json(&err);
                        if detail.len() < args.max_stdout_bytes {
                            println!("{detail}");
                        } else if args.max_stdout_bytes >= 40 {
                            println!("{{\"exit_code\":1,\"truncated\":true}}");
                        }
                    }
                    std::process::exit(1);
                }
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let ui_mode = args
                .ui_mode
                .or_else(|| std::env::var("GEMLATCH_UI_MODE").ok())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let web_model_candidates = parse_web_model_candidates(&args.web_models);
            let ui_mode = if args.task_reasoning.is_some() {
                Some("task".to_owned())
            } else {
                ui_mode
            };
            let review_model_candidates = parse_web_model_candidates(&args.review_models);
            if args.isolate {
                eprintln!(
                    "gemlatch isolate: the checkout uses {}; it excludes uncommitted workspace changes.",
                    args.base_ref.as_deref().unwrap_or("HEAD")
                );
            }
            let timeout_sec = gemlatch::delegate::parse_timeout_sec(
                args.timeout_sec,
                std::env::var("GEMLATCH_TIMEOUT_SEC").ok().as_deref(),
            );
            let managed = (args.isolate || args.detach).then(|| {
                gemlatch::runtime_state::ManagedTaskRequest {
                    isolate: args.isolate,
                    base_ref: args.base_ref,
                    export_patch_only: args.export_patch_only,
                    share_cargo_target: args.share_cargo_target,
                    timeout_sec: timeout_sec
                        .saturating_add(if args.cross_review {
                            args.review_timeout_sec
                        } else {
                            0
                        })
                        .saturating_add(60),
                    worker_pid: (!args.detach).then(std::process::id),
                }
            });
            let launch_stagger_ms = if args.concurrent {
                std::env::var("GEMLATCH_SWARM_STAGGER_MS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(2000)
            } else {
                0
            };
            let code = Box::pin(run_delegate(DelegateOptions {
                prompt,
                constraints: args.constraints,
                acceptance_criteria: args.acceptance_criteria,
                acceptance_commands: args.acceptance_commands,
                acceptance_cwd: args.acceptance_cwd,
                acceptance_timeout_sec: args.acceptance_timeout_sec,
                max_acceptance_retries: args.max_acceptance_retries,
                template: args.template,
                context_files: args.context_files,
                attachments: args.attachments,
                attach_any: args.attach_any,
                review_feedback: args.review_feedback,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode,
                model_source: None,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                continue_chat: args.continue_chat || args.tab_url.is_some(),
                tab_url: args.tab_url,
                force: args.force,
                timeout_sec,
                wait_for_approval: gemlatch::delegate::parse_wait_for_approval(
                    args.wait_for_approval,
                    std::env::var("GEMLATCH_WAIT_FOR_APPROVAL").ok().as_deref(),
                ),
                approval_timeout_sec: args.approval_timeout_sec,
                cache_ttl_sec: gemlatch::delegate::parse_cache_ttl_sec(
                    args.cache_ttl_sec,
                    args.no_cache,
                    std::env::var("GEMLATCH_CACHE_TTL_SEC").ok().as_deref(),
                ),
                delete_chat_after: gemlatch::delegate::parse_delete_chat_after(
                    args.delete_chat_after,
                    std::env::var("GEMLATCH_DELETE_CHAT_AFTER").ok().as_deref(),
                ),
                nudge_once: !args.no_nudge,
                allow_text_sentinel: args.allow_text_sentinel,
                format,
                selectors_path: args.selectors,
                workspace: args.workspace,
                report_path: args.report_path,
                max_stdout_bytes: args.max_stdout_bytes,
                cross_review: args.cross_review,
                review_model_candidates,
                review_timeout_sec: args.review_timeout_sec,
                fail_on_review_blocker: args.fail_on_review_blocker,
                persist_session: true,
                batch_id: None,
                batch_index: None,
                managed,
                detach: args.detach,
                allowed_write_globs: args.allowed_write_globs,
                forbidden_paths: args.forbidden_paths,
                lease_owner: None,
                allow_concurrent: args.concurrent,
                require_task_id: args.concurrent,
                base_head: None,
                launch_stagger_ms,
                fallback_account: parse_fallback_account(
                    args.fallback_account,
                    std::env::var("GEMLATCH_FALLBACK_ACCOUNT").ok().as_deref(),
                ),
                cancel_token: None,
                dispatch_paused: None,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::DelegateBatch(args)) => {
            let format = match args.format {
                CliFormat::Json => OutputFormat::Json,
                CliFormat::Markdown => OutputFormat::Markdown,
            };
            let mention = args
                .mention
                .or_else(|| std::env::var("GEMLATCH_MENTION").ok());
            let web_model_candidates = parse_web_model_candidates(&args.web_models);
            let code = Box::pin(run_delegate_batch(BatchCliOptions {
                batch_file: args.batch_file,
                resume: args.resume,
                max_parallel: args.max_parallel,
                base_ref: args.base_ref,
                export_patch_only: args.export_patch_only,
                share_cargo_target: args.share_cargo_target,
                port: args.port,
                cdp_port: args.cdp_port,
                mention,
                ui_mode: args.ui_mode,
                task_reasoning: args.task_reasoning,
                web_model_candidates,
                stop_on_error: args.stop_on_error,
                max_stdout_bytes: args.max_stdout_bytes,
                report_path: args.report_path,
                format,
                selectors_path: args.selectors,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::Workspace { action }) => {
            let code = match action {
                WorkspaceAction::Get { port } => run_workspace_get(port).await,
                WorkspaceAction::Set { path, port } => run_workspace_set(port, &path).await,
                WorkspaceAction::PauseWrites { port } => run_workspace_writes(port, true).await,
                WorkspaceAction::ResumeWrites { port } => run_workspace_writes(port, false).await,
            };
            std::process::exit(code);
        }
        Some(Commands::Doctor(args)) => {
            let format = match args.format {
                DoctorCliFormat::Text => DoctorFormat::Text,
                DoctorCliFormat::Json => DoctorFormat::Json,
            };
            let code = Box::pin(run_doctor(DoctorOptions {
                port: args.port,
                cdp_port: args.cdp_port,
                selectors_path: args.selectors,
                format,
                skip_cdp: args.skip_cdp,
            }))
            .await;
            std::process::exit(code);
        }
        Some(Commands::InstallRule(args)) => {
            let code = run_install_rule(InstallRuleOptions {
                agent: args.agent,
                mention: args.mention,
                lang: args.lang,
                scope: args.scope,
                mode: args.mode,
                project_dir: args.project_dir,
                dispatch_script: args.dispatch_script,
                ui_mode: args.ui_mode,
                web_model: args.web_model,
                output: args.output,
                dry_run: args.dry_run,
                force: args.force,
            });
            std::process::exit(code);
        }
        Some(Commands::Task { action }) => {
            let code = match action {
                TaskAction::CleanupChats {
                    port,
                    cdp_port,
                    workspace,
                    dry_run,
                    limit,
                } => run_cleanup_chats(port, cdp_port, workspace, dry_run, limit as usize).await,
                TaskAction::ProbeCdp {
                    cdp_port,
                    selectors,
                } => run_probe_cdp(cdp_port, selectors.as_deref()).await,
                TaskAction::Status { port, task_id } => {
                    run_task_status(port, task_id.as_deref()).await
                }
                TaskAction::Cancel {
                    port,
                    task_id,
                    abort_inflight,
                } => run_task_cancel(port, &task_id, abort_inflight).await,
                TaskAction::BatchStatus {
                    port,
                    batch_id,
                    summary,
                } => run_batch_status(port, batch_id.as_deref(), summary).await,
                TaskAction::BatchCancel {
                    port,
                    batch_id,
                    abort_inflight,
                } => run_batch_cancel(port, &batch_id, abort_inflight).await,
                TaskAction::Submit {
                    port,
                    task_file,
                    prompt,
                    constraints,
                    acceptance_commands,
                    acceptance_criteria,
                    acceptance_cwd,
                    acceptance_timeout_sec,
                    max_acceptance_retries,
                    template,
                    context_files,
                    review_feedback,
                    force,
                } => match resolve_prompt(task_file, prompt) {
                    Ok(p) => {
                        run_task_submit(
                            port,
                            TaskSubmitOptions {
                                prompt: p,
                                constraints,
                                acceptance_criteria,
                                acceptance_commands,
                                acceptance_cwd,
                                acceptance_timeout_sec,
                                max_acceptance_retries,
                                template,
                                context_files,
                                review_feedback,
                                force,
                            },
                        )
                        .await
                    }
                    Err(error) => {
                        eprintln!("gemlatch task submit: {error}");
                        1
                    }
                },
            };
            std::process::exit(code);
        }
        None => {
            if let Err(error) = run(cli).await {
                eprintln!("gemlatch: {error}");
                std::process::exit(1);
            }
        }
    }
}
