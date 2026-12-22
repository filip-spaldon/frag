# frag

A terminal session hub for AI coding agents. frag runs **Claude Code**, **Codex** and
**Google Antigravity (`agy`)** in its own agent homes, gives them one shared layer of
instructions, skills, subagents, memory, MCP servers and settings, and keeps a single session
history across all of them. frag runs agents as headless crew roles or directly through
`frag <agent>`. The TUI continues any session, including an old one, as a crew.

## Features

- **Crew.** A team of agent roles (Coordinator, Planner, Executor, Tester, Reviewer) works on one
  goal in your folder, with tracked changes, approvals and undo. See [Crew](#crew).
- **Session history.** List, search and read sessions from all supported agents. Older
  multi-agent sessions retain their full indexed history. Tool outputs are available through
  the MCP tools `history_search`, `history_show` and `history_tool_output`.
- **Shared layer** in `~/.config/frag` (a git repo of its own): `AGENTS.md` plus per-agent
  overlays, skills, subagents, memory, shared MCP servers (secrets kept in an untracked
  `mcp.local.toml`) and agent settings.
- **Separate agent homes.** frag runs agents with `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and a
  separate Antigravity profile. Your own `~/.claude`, `~/.codex` and `~/.gemini` are only read
  (by `frag setup`) and never written.
- **TUI**: session list with sorting and filters, grouped full-text search, session detail
  and a settings modal. It adapts to narrow and low terminals.
- **Per-role choices**: agent, model and effort per crew role, with role defaults and presets in
  `config.toml` (Settings, Roles tab). Model and effort pickers use live agent catalogs.
- **Usage**. Press `u` or run `frag usage` for live subscription quotas and local usage stats.
  Quotas and catalogs have no disk cache. frag's curl calls ignore `~/.curlrc`.
- **Curation**: subagent runs, one-shot `-p`/`exec` calls and empty sessions are hidden by
  default (`frag ls --all` shows them). Deletion goes to a trash first.
- **Team workspaces** (optional): share memory notes, sessions and read-only crew snapshots
  through a self-hosted `frag-server`. See [Team workspaces](#team-workspaces).

## Requirements

- Linux or macOS (Apple Silicon and Intel)
- A recent stable Rust toolchain (edition 2024) to build from source
- At least one of: `claude` (Claude Code), `codex` (Codex CLI), `agy` (Antigravity CLI)

## Install

```sh
cargo install --locked --git https://github.com/filip-spaldon/frag
```

This builds the latest final release from `master`. Or download a prebuilt binary (Linux
`x86_64`, macOS `aarch64` / `x86_64`) from the
[releases](https://github.com/filip-spaldon/frag/releases) and put it on your `PATH`.

Beta versions are marked as pre-releases. To build one, pass its tag, for example
`--tag v0.10.0-beta.1`. Betas carry new features before a final release and may change.

## Getting started

```sh
frag setup    # choose agents and what to copy from your own agents
frag login    # log in to frag's home of each agent (separate from your own login)
frag          # open the TUI
```

Other commands:

```sh
frag login [agent]                     # log in to frag's home of an agent
frag claude                           # open Claude directly (also frag codex, frag agy)
frag ls / frag search <text> / frag show <id>
frag doctor                            # versions, formats, protected paths
```

In the TUI press `?` for help, `,` for settings, or `n` for a new crew. Press `Enter` on an old
session to choose roles and continue it as a crew. In the console, use `F1` for help while typing.

Mouse input is on by default. Click a session to select it and double-click to open it. Click
tabs, fields, visible shortcut labels and Chat headings directly. The wheel scrolls the pane
under the pointer. To approve a request, press and release on the same control. Confirmations
that ask you to type a word still require that word.

Drag over text and release to copy it. Hold near the top or bottom of a pane to scroll.
Double-click a word or triple-click a logical line to copy it. Wrapped text rejoins on copy.
Chat borders and Diff markers stay out of the clipboard. Click elsewhere or press `Esc` to
clear the highlight. On list rows, double-click still opens the session.

frag tries `wl-copy` on Wayland, `xclip` or `xsel` on X11, and `pbcopy` on macOS.
Without a helper it requests clipboard access through OSC 52 (up to 48 KiB). The terminal
must allow clipboard writes. In tmux, `tmux set -s set-clipboard on` lets applications
set the clipboard. Enable this only if you trust the applications in your tmux server.

Hold Shift while dragging for native terminal selection where supported. To switch mouse
input and selection off or back on, open Settings with `,`, select Config and press `m`.
The change takes effect immediately and is saved as `mouse` under `[frag]` in `config.toml`.

Use the direct commands if the TUI or a crew is unavailable. Each forwards agent arguments
as given, for example `frag claude --resume` or `frag codex --help`. Direct launches use
the agent's own interface and approvals with frag's shared settings, history and memory.
If the shared layer fails to sync, frag warns and starts the agent with its existing home.

## Crew

A crew is a team of agents that works on one task in your folder. A Coordinator routes the work,
an optional Planner writes the plan, an Executor edits, an optional Tester tries each change and
an optional Reviewer reads it. Every role has its own agent, model and effort. frag keeps the
session, the history and the shared layer; the agents only execute.

Start one in the TUI with `n` (pick folder, changes mode, approvals and preset), then type the
goal in the console. `enter` on an older session continues it as a crew. From the CLI:

```sh
frag crew new --preset default --changes snapshots --prompt "add a --json flag"
frag crew ls                           # crews, newest activity first
frag crew show <id> | frag crew log <id> [--follow]
frag crew message <id> "also update the docs"   # start with @role to address another role
frag crew answer <id> <request> <text>  # answer a question, or allow/deny a request
frag crew run-tasks <id> 2 3           # run proposed tasks (the console's /fix 2 3)
frag crew pause|resume|stop <id>
frag crew run <id>                     # continue a stopped or paused crew in the foreground
frag crew undo <id> <task> --confirm undo
frag crew finish <id> merge|keep|discard
```

Presets: `default` (all five roles), `cheap` (Coordinator, Executor, Reviewer on cheaper models)
and `review-only` (reviews current changes, no Planner). Save your own with `ctrl+s`; they go to
`[crew.presets.<name>]` in `config.toml`.

The console shows Chat, Plan, Diff and Roles. Diff previews edits while the Executor works.

- Approvals default to `auto`. `ask` shows a card for permission requests. Deny is preselected.
  `bypass` requires typing `bypass`.
- Planner and Reviewer are read-only. The Coordinator has no file tools.
- Changes are tracked: `snapshots` (private store, per task or file undo), `git` (a branch
  `frag/<session>`, one commit per accepted task, never pushed) or `off`. Undo and discarding
  a branch need typed confirmation. In Git mode, frag names new protected files and leaves
  them out of commits, including `.env`, `.ssh`, agent directories and build output such as
  `target`.
- A crew has no token or time limit. A rate-limited role waits for its reset. Other roles can
  keep working.
- A review-only crew proposes fixes as tasks. They run only when you choose them (`/fix` in the
  console, `frag crew run-tasks` from the CLI).

## Memory

Out of the box, frag gives Claude, Codex and Agy a shared memory system with zero extra setup:

- **Curated Markdown wiki** in `~/.config/frag/memory/` (git-tracked, pinned by default) plus
  **local session episodes** in `~/.local/share/frag/memory/episodes/` (mode `0700`, outside git).
- **Derived SQLite FTS5 / graph / decay index** inside `frag.db`, with diacritic-insensitive
  matching, `[[wikilinks]]` 1-hop expansion, salience/time decay and automatic secret redaction.
- **Automatic work capture** on `frag memory capture` and `frag watch` idle (zero-LLM episode
  plus detached background extraction when enabled), shared across agents via MCP tools
  (`project_brief`, `memory_query`, `memory_read`, `memory_write`).

Useful commands:

```sh
frag memory search <query>             # project-aware hybrid search
frag memory ls [--stale]               # list indexed notes and retention
frag memory capture [--llm]            # capture episodes from sessions
frag memory consolidate [--llm]        # deduplicate or promote episodes
frag memory sweep [--apply]            # dry-run decay/expiry (or --apply)
frag memory reindex                    # rebuild index from Markdown files
frag memory stats                      # index counts and broken wikilinks
```

### Optional semantic embeddings (Ollama / LM Studio)

Keyword + graph + decay search works without an embedding model. To blend semantic vector
similarity (silently falling back to FTS5 if the server is stopped):

1. Pull an embedding model (or load one in LM Studio on `127.0.0.1:1234`):
   ```sh
   ollama pull bge-m3
   ```
2. Add to `~/.config/frag/config.toml` (loopback-only by default):
   ```toml
   [memory.embeddings]
   endpoint = "http://127.0.0.1:11434/v1/embeddings"
   model = "bge-m3"
   ```

## Team workspaces

Team workspaces are optional. A self-hosted `frag-server` (PostgreSQL with pgvector) shares
memory notes, workspace instructions and skills, and team sessions. You continue a teammate's
session as your own; theirs does not change. Your personal store stays local.

**Fresh server**

```sh
cd crates/frag-server
cp .env.example .env && chmod 600 .env
# Fill FRAG_PG_PASSWORD and FRAG_BOOTSTRAP_SECRET (e.g. `openssl rand -hex 32`).
```

Choose how clients reach frag-server before starting Compose.

- **HTTPS proxy.** Set `FRAG_PUBLIC_URL=https://frag.example.com` and
  `FRAG_TRUST_PROXY=true`. Keep frag-server bound to loopback behind the trusted
  TLS reverse proxy. The proxy must discard client-provided forwarded headers and
  set `X-Forwarded-Proto` and `X-Forwarded-For` from the connection it handles.
  Open `https://frag.example.com/admin` to use the secure admin cookie.
- **SSH tunnel only.** Set `FRAG_PUBLIC_URL=http://127.0.0.1:8787` and
  `FRAG_TRUST_PROXY=false`. Keep frag-server bound to loopback. Run
  `ssh -N -L 127.0.0.1:8787:127.0.0.1:8787 user@server` on your machine, then
  open `http://127.0.0.1:8787/admin`.

```sh
docker compose up -d --build
```

**First admin and tokens.** In `/admin`, enter `FRAG_BOOTSTRAP_SECRET`, create the
admin user and workspace, then issue per-member `rw` or `ro` tokens. Members
join with:

```sh
frag workspace join <url> --workspace <id> --token <token> --projects <project>
frag workspace sync
```

**Backup and restore** (`pg_dump` custom format, mode `0600`)

```sh
./deploy/backup.sh /path/to/frag-$(date -u +%Y%m%d).dump
./deploy/restore.sh /path/to/frag-20261222.dump frag_recovered
# After verifying the new database, set FRAG_PG_DB=frag_recovered in .env.
docker compose up -d
```

Restore creates the named database and stops if that name already exists. The
existing database stays available during verification. Keep clients off the
restore target until you verify it. Use a fresh name on retry.

For external PostgreSQL, set `FRAG_DATABASE_URL` to an existing database on the
target server using a role with database creation rights and the privileges
needed to restore the backup's extensions. After verification, set the database
name in frag-server's `FRAG_DATABASE_URL` to the new name and restart frag-server.

**Update:** pull the new revision, back up first, then rebuild and restart (migrations run on start):

```sh
git pull
./deploy/backup.sh /path/to/pre-update.dump
docker compose up -d --build
```

Before anything leaves your machine, frag scans it for secrets and refuses to send it (or
redacts it with `--redact`). The server scans every write again. Details are in
[SPEC.md](SPEC.md), section 16.4.

## Data locations

| Path | Content | In git |
|---|---|---|
| `~/.config/frag` | shared layer: instructions, skills, memory, MCP, settings | yes, your own repo |
| `~/.local/share/frag/frag.db` | session index, memory index and full-text search | no |
| `~/.local/share/frag/memory/episodes` | auto-captured local session episodes | no |
| `~/.local/share/frag/env/<agent>` | frag's agent homes, including logins and transcripts | no |
| `~/.local/share/frag/snapshots` | private change stores of crews in snapshots mode | no |
| `~/.local/share/frag/crew-images` | images attached to crew messages | no |
| `~/.local/share/frag/workspaces`, `quarantine` | team workspace caches, blocked secret captures | no |

The index and agent homes contain full transcripts, which may include secrets from command
output. Keep them out of version control.

## Status

Early and evolving. Native session formats of the agents are undocumented and change between
versions; frag reads them defensively, and `frag doctor` reports format problems. The design
is in [SPEC.md](SPEC.md), the change log in [CHANGELOG.md](CHANGELOG.md).

## Development

New work happens on feature branches that merge into `dev` after a local test. Beta releases are
tagged from `dev`. `master` holds final versions only, and final releases are tagged from it. CI
runs the tests and strict Clippy on Linux and macOS for `master`, `dev` and pull requests.

## License

MIT
