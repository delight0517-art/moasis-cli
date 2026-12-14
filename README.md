# M-Oasis MCP (`moasis-cli`)

A **zero-dependency pure Rust** CLI and [Model Context Protocol (MCP)](https://modelcontextprotocol.io) stdio server for autonomous app-release continuity, low-token browser handoffs, evidence-gated checkpoints, and multi-day review resume scheduling.

> **Zero external crates.** Compiles directly with `rustc` / `cargo` using only the Rust standard library.

---

## Key Features

- **Release Continuity Hub (`moasis_release_*`)**
  - `moasis_release_resume` (with `compact=true` mode), `moasis_release_checkpoint` (with optimistic CAS `expected_revision` and `handoff_new_chat=true`), `moasis_release_list`, `moasis_release_audit`, and `moasis_release_parallel_plan` (with `compact=true`, `spawn_chats=true`) for isolated multi-platform lanes (`ios`, `android`, `macos`, `steam`, `web`).
  - **Lightweight Slice Handoff & Context-Bloat Prevention (`moasis_session_handoff`)**: Immediately packages a bounded compact handoff prompt (`<= 2400` chars) from any release `job_id` or standalone task (`goal`, `completed`, `next_slice`, `files`) and spawns a fresh Antigravity conversation via `ConversationService/CreateConversation` (or gracefully returns `compact_prompt` when `spawn=false` or in Codex/Claude).
  - **Multi-Day Auto-Resume & Loop Guard (`LOOP_GUARD_BLOCKED`)**: When a build is submitted for review (e.g. App Store Connect / Google Play 2–3 day review), `moasis_release_checkpoint` (`status: "submitted"`) or `moasis_release_schedule_resume` predicts an appropriate wait ETA (supporting `delay_days`, `delay_hours`, `delay_minutes`, `delay_seconds`) and schedules a macOS `launchd` wakeup (`com.moasis.release.resume.<job_id>`) that spawns a fresh Antigravity conversation to re-check URLs and `follow_up_items`.
  - **Progress-Based Re-Check & Anti-Loop Protection**: Tracks `last_job_revision` + `last_progress_signature` across repeated checks, applies exponential backoff when no progress is detected, and halts repeated empty loops with `LOOP_GUARD_BLOCKED` after `max_no_progress_attempts` (default `2`) unless new progress is checkpointed or `force: true` is passed.
- **Low-Token Browser Control & User Login Handoff (`threef_*`, `pw_*`)**
  - Compact ARIA accessibility tree snapshots (`threef_aria`, `pw_aria`), user-gated mutations (`CONSENT_REQUIRED`), and non-blocking login/2FA handoffs (`threef_handoff`, `threef_wait_handoff`) with automatic background resume when sign-in completes.
- **Approvals, QA Vault & Asset Registry**
  - One-operation approval workflow (`moasis_approvals_list`, `moasis_approval_request`, `moasis_approval_approve_once`).
  - Reusable release Q&A (`moasis_qa_get`, `moasis_qa_save`) and asset vault (`moasis_assets_*`).
- **Store Helpers (`moasis_steam_*`, `moasis_kmong_android_*`)**
  - Steamworks VDF generation/preflight (`steamcmd` wrapper) and closed-testing inbox/state tracking.
- **Built-in Self-Update & Auto-Update (`moasis update`)**
  - Checks GitHub Releases, verifies SHA-256 checksums, tests the staged binary before atomic swap, falls back to `--from-source` builds, and manages an optional daily macOS `launchd` auto-updater.

---

## Quick Install

### One-Line Install (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/delight0517-art/moasis-cli/main/install.sh | bash
```

Non-interactive install with daily auto-update enabled:

```bash
curl -fsSL https://raw.githubusercontent.com/delight0517-art/moasis-cli/main/install.sh | bash -s -- --yes --auto-update
```

### Install from Local Checkout

```bash
git clone https://github.com/delight0517-art/moasis-cli.git
cd moasis-cli
./install.sh
```

What `install.sh` does:
1. Downloads the verified prebuilt release archive for your platform (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`) and verifies `checksums.txt` SHA-256 (or builds from source via `cargo build --release` when `--from-source` is passed or no prebuilt binary exists).
2. Installs `moasis` (and `moasis-cli` symlink) into `~/.local/bin` (configurable via `--prefix <dir>`).
3. Adds `~/.local/bin` to `PATH` in `~/.zshrc` / `~/.bashrc` if needed (skip with `--skip-path`).
4. Automatically registers `moasis` in detected AI MCP clients (skip with `--skip-mcp`, or filter with `--clients antigravity,codex,claude`).
5. Applies built-in AI session-guard policies (`auto-slice-chain`, `moasis-light-session`) when Antigravity/Codex directories exist (skip with `--skip-policies`).
6. Optionally enables daily background auto-update on macOS (`--auto-update` / `--no-auto-update`).
7. Verifies `moasis --version` and runs an MCP `initialize` + `tools/list` smoke test.

### Build Manually with Cargo

Requires Rust 1.75+ (2021 edition):

```bash
cargo install --path . --locked
```

---

## MCP Client Configuration

If you ran `install.sh` without `--skip-mcp`, your MCP clients are configured automatically. Restart your client after installing or updating.

### Antigravity (`~/.gemini/config/mcp_config.json`)

```json
{
  "mcpServers": {
    "moasis": {
      "command": "/Users/<you>/.local/bin/moasis",
      "args": ["mcp"],
      "disabled": false
    }
  }
}
```

### Codex CLI (`~/.codex/config.toml`)

```toml
[mcp_servers.moasis]
command = "/Users/<you>/.local/bin/moasis"
args = ["mcp"]
```

### Claude Code / Claude Desktop (`~/.claude.json`)

```json
{
  "mcpServers": {
    "moasis": {
      "command": "/Users/<you>/.local/bin/moasis",
      "args": ["mcp"]
    }
  }
}
```

---

## Lightweight Session Splitting & Context-Bloat Prevention Guide

Long multi-step releases accumulate massive context (browser snapshots, build logs, 40-item evidence histories), driving up LLM token costs. M-Oasis enforces a **one-slice-per-chat** workflow:

1. **Resume Compactly (`compact=true`)**
   - Always load jobs with `moasis_release_resume(job_id_or_app="detox-ios", compact=true)`.
   - Returns only the last 4 completed steps and last 3 truncated evidence items instead of the full history.
2. **Zero-Screenshot Browser Control**
   - Use `threef_aria` / `pw_aria` (~150–300 tokens) before `threef_read` / `pw_read`. Avoid PNG screenshots unless strictly needed for visual QA.
3. **Cut Sessions at Phase Boundaries (`~15` tool calls cap)**
   - Split releases into small phases (`preflight/build` → `upload` → `metadata/assets` → `submit/review`).
   - Option A — **Checkpoint + Immediate New Chat**:
     ```json
     moasis_release_checkpoint({
       "job_id": "detox-ios",
       "step": "metadata-saved",
       "status": "in_progress",
       "next_action": "Verify build processing and submit for App Store review",
       "expected_revision": 2,
       "handoff_new_chat": true
     })
     ```
   - Option B — **Standalone or Explicit Slice Handoff**:
     ```json
     moasis_session_handoff({
       "job_id": "detox-ios",
       "next_slice": "Submit build 55 for review",
       "files": ["pubspec.yaml"],
       "notes": "Screenshots already uploaded"
     })
     ```
     - In Antigravity, this invokes `ConversationService/CreateConversation` immediately and returns `conversation_id` + `estimated_tokens`.
     - In Codex / Claude Code (or with `spawn=false`), it returns `spawned: false` with the bounded `compact_prompt` (`<= 2400` chars) ready to start a clean session.
4. **Split Multi-Platform Releases Across Chats**
   - Call `moasis_release_parallel_plan(targets="detox:ios,detox:android", compact=true, spawn_chats=true)` so each platform runs in its own isolated chat and browser `session`.
5. **Apply Built-In Agent Policies**
   - Run `moasis policies list` / `moasis policies install` (or `moasis policies ui`) to manage `auto-slice-chain` and `moasis-light-session` across Antigravity (`~/.gemini/config/skills/`) and Codex (`~/.codex/AGENTS.md`).

---

## Updating & Auto-Update

Check your installed version and whether a newer release is available:

```bash
moasis --version
moasis update --check
```

Update manually (downloads verified release binary or falls back to source):

```bash
moasis update
```

Force rebuild from the latest `main` branch via `cargo`:

```bash
moasis update --from-source
```

Manage daily background auto-update (macOS `launchd` agent `com.moasis.autoupdate`):

```bash
moasis update --auto on      # Enable daily background check & update
moasis update --auto status  # Inspect current status & last check metadata
moasis update --auto off     # Disable background auto-update
```

> On Linux, schedule `moasis update --quiet` in `crontab` or a systemd user timer.

---

## Uninstall

### One-Line Uninstall

```bash
curl -fsSL https://raw.githubusercontent.com/delight0517-art/moasis-cli/main/uninstall.sh | bash
```

Or from a local checkout:

```bash
./uninstall.sh
```

By default, `uninstall.sh`:
- Stops and removes the `com.moasis.autoupdate` LaunchAgent
- Removes `moasis` entries from Antigravity, Codex, and Claude MCP configs without touching other servers
- Deletes `~/.local/bin/moasis`, `~/.local/bin/moasis-cli`, and `~/.local/bin/moasis.bak`
- Removes the `# >>> moasis-cli >>>` PATH block from `~/.zshrc` / `~/.bashrc`
- **Preserves** saved state in `~/.local/share/moasis`

To delete all saved release jobs, journal entries, Q&A, assets, and scheduled resume LaunchAgents as well:

```bash
./uninstall.sh --purge --yes
```

---

## CLI Quick Reference

```bash
moasis --version
moasis mcp
moasis update [--check | --force | --from-source | --auto on|off|status]
moasis policies [list | install | enable <id> | disable <id> | ui]
moasis release-job <list | resume <job_or_app> [--compact] | checkpoint <job_id> ...>
moasis handoff-chat [--job-id <id>] [--goal <text>] [--next-slice <text>] [--dry-run]
moasis release <schedules | schedule-resume --job-id <id> ... | fire-resume --job-id <id> | handoff-chat ...>
moasis steam <list | init <slug> ... | preflight <id> | vdf <id> | upload <id> | partner <id>>
moasis browser <status | policy | aria | read | open <url> | act "<action>">
moasis approvals [list]
moasis approve <prompt_id> [--mode once|session|always]
moasis reject <prompt_id> [--reason <msg>]
```

---

## Environment Variables & Local State

| Variable | Purpose | Default |
|---|---|---|
| `MOASIS_BIN_DIR` | Target binary directory for `install.sh` / `uninstall.sh` | `~/.local/bin` |
| `MOASIS_DATA_DIR` | Root directory for M-Oasis local data | `~/.local/share/moasis` |
| `MOASIS_RELEASE_DIR` | Release job state & schedules directory | `~/.local/share/moasis/release-jobs` |
| `MOASIS_JOURNAL_DIR` | Per-project memory journal directory | `~/.local/share/moasis/journal` |
| `MOASIS_PROJECTS_CONFIG` | Optional project registry JSON path | `~/.moasis/projects.json` (fallback `~/.deletefix/projects.json`) |
| `MOASIS_UPDATE_REPO` | GitHub `owner/repo` for self-updates | `delight0517-art/moasis-cli` |
| `MOASIS_HANDOFF_MODEL` | Default model for `moasis_session_handoff` / `handoff_new_chat` | `ANTIGRAVITY_MODEL` or `flash` |
| `MOASIS_PLAY_CONSOLE_DEVELOPER_ID` | Optional Play Console developer ID filter for URL slot normalization | Any `developers/<id>` URL |
| `MOASIS_PLAY_CONSOLE_USER_INDEX` | Google account index (`/u/<N>/`) for Play Console URLs | `0` |
| `THREEF_BUNDLE_ID` | macOS bundle ID for 3F Browser deep-link wakeups | `com.rogan.threef.browser` |

All local state files are stored on your machine under `~/.local/share/moasis` and `~/.moasis` with restricted permissions (`0700` directories, `0600` state files on Unix). Never store passwords, passkeys, cookies, or API tokens in release checkpoints or Q&A entries.

---

## License

MIT — see [LICENSE](LICENSE).
