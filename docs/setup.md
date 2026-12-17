# Setup, Connection & Testing Guide

## Prerequisites

**The main Gemini Web prerequisite is an English interface**: set your Google Account language to **English (United States)** and reload Gemini Web before looking for Developer Mode.

- **Rust Toolchain**: Rust `1.96+` (Edition `2024`; required only when building from source — prebuilt releases do not need Rust).
- **Public HTTPS Tunnel CLI**: [ngrok](https://ngrok.com/) (**recommended** — includes a free static domain on signup and avoids Cloudflare rate limits during frequent tool calls) or [`cloudflared`](https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/downloads/) in `PATH` (or placed in the extraction/repo root on Windows).
- **Gemini Web Account**: use a personal Google account, enable Gemini Apps Activity / History, and check for Developer Mode (`gemini.google.com/devmode`). See [Google's Custom Connected Apps documentation](https://support.google.com/gemini/answer/17209137).
- **Subagent Delegation (optional)**: Chrome (or Microsoft Edge as automatic fallback via `scripts/start-chrome.ps1` using a separate `gemlatch-edge-profile`) started with loopback `--remote-debugging-port=9222` and a dedicated `--user-data-dir=<path>` (since Chrome 136, the default profile silently ignores `--remote-debugging-port`; sign in once in that profile). `scripts/start-chrome.ps1` and `--new-chat` open `https://gemini.google.com/app?hl=en` to keep UI text English, though Google Account language **English (United States)** is still required for `</> Developer Mode`.

(Availability reference: US region and age 18+ may affect access. Check whether Developer Mode is actually available for your account; the language setting alone does not guarantee access.)

## Installation & Startup

### 1. Prebuilt Releases (Unzip and Run)

Download the matching archive from [GitHub Releases](https://github.com/DicSeek/gemlatch/releases/latest) (each archive contains a single top-level directory) and verify integrity with `SHA256SUMS.txt`:

| Platform | Archive | How to start |
|---|---|---|
| Windows (x86_64) | `gemlatch-<version>-windows-x86_64.zip` | Double-click `start.bat` (reuses last workspace or prompts for a path; invokes `scripts\start.ps1` with `-ExecutionPolicy Bypass`) |
| Linux (x86_64) | `gemlatch-<version>-linux-x86_64.tar.gz` | `./gemlatch --root <project> --allowlist ./allowlist.toml --key-file ./secret.key` |
| macOS (Apple Silicon) | `gemlatch-<version>-macos-aarch64.tar.gz` | `./gemlatch --root <project> --allowlist ./allowlist.toml --key-file ./secret.key` |

Portable & key-file note: manual CLI (`--key-file ./secret.key`, or omitted to default to `secret.key` next to the binary) **auto-generates** a 256-bit key file on first run (`0600` on Linux/macOS); Windows `start.bat` / `scripts/start.ps1` stores generated runtime files under `.runtime/secret.key`. `scripts/start.ps1` (and `start.bat`) defaults to `-Tunnel auto` (prefers `ngrok` if installed, else falls back to `cloudflared`), and also accepts `-Tunnel ngrok` or `-Tunnel cloudflared`.

**Two tunnel paths** (or drop `ngrok.exe` / `cloudflared.exe` into the extraction root):
- **30-second tryout (no signup)**: install `cloudflared` (`winget install Cloudflare.cloudflared`) for instant Quick Tunnels (note: the URL changes on each restart).
- **Long-term static URL (recommended)**: install `ngrok` (`winget install Ngrok.Ngrok && ngrok config add-authtoken <token>`). Free ngrok accounts include 1 permanent static domain; pass `-NgrokDomain <domain>` once and `start.ps1` saves it to `.runtime/ngrok-domain.txt` so future `start.bat` / `start-delegate.bat` double-clicks reuse the same URL automatically.

### 2. Build from Source (Optional)

```powershell
git clone https://github.com/DicSeek/gemlatch.git
cd gemlatch
cargo build --release --locked
```

Produces `target/release/gemlatch.exe` (Windows) or `target/release/gemlatch` (Linux/macOS).

### 3. Scripts vs Examples: Which Script Is for What

| Directory | Audience & Role | Files |
|---|---|---|
| `scripts/` | **Daily gateway & tunnel operations (Windows)** — run directly by the user | `start.bat`, `start-delegate.bat`, `start.ps1`, `start-chrome.ps1`, `stop.ps1`, `rotate-key.ps1`, `verify-public.ps1`, `e2e-verify.ps1` |
| `examples/` | **Opt-in delegation & allowlist templates** — copied/adapted for host agents (Claude Code / Cursor / Antigravity) | `dispatch-delegate.ps1`, `dispatch-delegate.sh`, `delegation-rule*.md`, `allowlist.*.toml` (see [examples/README.md](../examples/README.md)) |

Runtime artifacts (`.runtime/secret.key`, `.runtime/current-mcp-url.txt`, logs, PIDs) are stored under `.runtime/` (gitignored).

```powershell
.\scripts\start.ps1 -Workspace "D:\path\to\your\project"                         # Default safe mode (8 tools, -Tunnel auto: prefers ngrok, else cloudflared)
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -Tunnel ngrok           # Force ngrok (pass -NgrokDomain <domain> once to save to .runtime/ngrok-domain.txt)
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -Tunnel cloudflared     # Force cloudflared Quick Tunnel
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -EnableDelegate         # Subagent delegation (worker + host batch tools, -Tunnel auto; debug Chrome 9222)
.\scripts\start-chrome.ps1                                                       # Launch Chrome (or fallback to Edge with gemlatch-edge-profile) on CDP 9222 at https://gemini.google.com/app?hl=en
.\gemlatch.exe install-rule --agent antigravity --mention <AppName>              # Install host-agent delegation rule (antigravity | claude | cursor)
.\gemlatch.exe install-rule --agent claude --mention <AppName> --mode skill     # On-demand SKILL.md instead of an always-on rule (no per-chat context cost)
.\scripts\start.ps1 -Workspace "D:\path\to\your\project" -TunnelProtocol http2   # Use HTTP/2 for cloudflared if UDP 7844 (QUIC) is blocked
.\scripts\stop.ps1                                                               # Stop gateway & tunnel (removes current-mcp-url.txt, keeps secret.key)
.\scripts\rotate-key.ps1                                                         # Rotate 256-bit key (keeps previous tunnel provider/domain)
.\scripts\verify-public.ps1 -FullSmoke                                           # Read-only public endpoint check (never prints secret.key)
.\gemlatch.exe doctor --port 3006 --cdp-port 9222                                # One-command health check (add --skip-cdp for Mode 1 only)
```

On startup, `start.ps1` generates/reuses `.runtime/secret.key`, launches the selected tunnel (`cloudflared` or `ngrok`), verifies a live public `POST /mcp/<key>` `initialize` (`2025-11-25`) handshake, writes the full URL to `.runtime/current-mcp-url.txt`, and copies it to your clipboard. **Treat the full MCP URL as a password.**

### 4. Linux / macOS / Manual CLI

```bash
./target/release/gemlatch --root /path/to/your/project --allowlist ./allowlist.toml --key-file ./secret.key --host 127.0.0.1 --port 3006 --enable-delegate
# Optional cross-directory browsing/editing without delegation:
./target/release/gemlatch --unrestricted-fs --root /path/to/projects --allowlist ./allowlist.toml
```

Keep `--allowlist` outside `--root` (startup fails closed otherwise). If `./secret.key` does not exist yet, `gemlatch` auto-creates it on first run with `0600` permissions (omit `--key-file` to default to `secret.key` alongside the binary; Windows `scripts/start.ps1` uses `.runtime/secret.key`). In a second terminal, run `ngrok http 127.0.0.1:3006` (recommended) or `cloudflared tunnel --url http://127.0.0.1:3006 --no-autoupdate`, then combine `https://<your-domain>` with the 43-char key in `./secret.key`: `https://<your-domain>/mcp/<43-char-key>`.

## Connect in Gemini Web

1. **Set Google Account language to English (United States)** at [myaccount.google.com/language](https://myaccount.google.com/language) and reload Gemini Web.
2. **Open Developer Mode**: at [gemini.google.com](https://gemini.google.com), open the top-left sidebar and click `</> Developer Mode` under **Preferences**.
3. **Create a Custom MCP App**: paste your full `https://.../mcp/<key>` URL and select `Streamable HTTP`.
4. **Verify the discovered tool count.** Expect **8** (safe mode), **9** (`--enable-shell-exec`), **10** (`--enable-delegate`), or **11** (both). With `--enable-read-image`, each count increases by one, up to **12** tools with all three flags. Run `.\scripts\verify-public.ps1 -FullSmoke` if counts differ.
5. **Chat with `@<AppName>`**: mention `@<AppName>` **once per new conversation** to activate it (follow-up turns in the same chat do not need `@`; `gemlatch delegate --new-chat --mention <name>` handles activation and `--continue` skips `@`).

![Demo 1: @gemlatch local coding agent & official Allow/Deny card](images/demo-1-coding-agent.gif)

For host-agent subagent wiring (Chrome 136 CDP, `examples/delegation-rule*.md`, `examples/dispatch-delegate.*`, `workspace set`), see [delegate-guide.md](delegate-guide.md).

## Troubleshooting

- **Cloudflare Quick Tunnel rate limits & conflicts**: free Quick Tunnels issue a new `*.trycloudflare.com` hostname on every restart and may hit `HTTP 429` when restarted rapidly. Prefer **ngrok's free static domain** or a **Cloudflare Named Tunnel** (`https://mcp.yourdomain.com/mcp/<key>`). Quick Tunnel also fails if `~/.cloudflared/config.yml` or `config.yaml` exists; `scripts/start.ps1` detects this and aborts without editing your config.
- **Target repo `.gitignore`**: add `.mcp-trash/` to your target workspace's `.gitignore` so snapshots and `state.json` stay local.
- **Frequent Allow / Deny popups in Gemini Web**: see the [Allow / Deny popup FAQ in delegate-guide.md](delegate-guide.md#6-faq为什么-gemini-网页端会一直弹-allow--deny-授权窗口如何减少弹窗) for why Google Developer Mode prompts on writes and how to minimize popups compliantly.

## Testing & Verification

```powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Process-tree tests compile `tests/support/process_fixture.rs` with `rustc` at runtime, so `rustc` must be on `PATH`. On Windows with gateway + tunnel running, run the 14-item end-to-end suite via `.\scripts\e2e-verify.ps1 -Workspace "D:\path\to\your\project"`. For a standalone local HTTP read-only smoke test without a tunnel, use [`tests/http_smoke.py`](../tests/http_smoke.py).
