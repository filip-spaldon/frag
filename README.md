# frag

A terminal hub for AI coding agents. frag opens **Claude Code**, **Codex**, **Google
Antigravity (`agy`)** and **GitHub Copilot** as you installed them, keeps one history across all of them, and lets them work
together as a crew. A session begun in one agent goes on in another with a handoff.

## Features

- **One history.** List, search and read the sessions of all agents. Agents reach it through frag's
  MCP server. A new store starts empty; `frag import` brings older sessions in one by one.
- **Any session in any agent.** Each agent keeps its own native session. A new agent gets a short
  handoff; when you return to an earlier one, its session resumes with the news since then.
- **Background.** Agents and crews run in processes of their own. `ctrl+]` returns to the list, and
  closing frag stops nothing. Inside herdr and herdr-app each one opens in its own tab.
- **Crew.** A Coordinator you talk to and roles of any agent, defined once. See [Crew](#crew).
- **Shared rules, skills and memory** in `~/.agents`, used by all agents. See [Setup](#setup).
- **Usage.** `u` or `frag usage` shows live subscription quotas and local usage.
- **Team workspaces** (optional): share memory notes, sessions and crews through a self-hosted
  `frag-server`. See [Team workspaces](#team-workspaces).

## Requirements

- Linux or macOS (Apple Silicon and Intel)
- A recent stable Rust toolchain (edition 2024) to build from source
- At least one of: `claude` (Claude Code), `codex` (Codex CLI), `agy` (Antigravity CLI), `copilot` (GitHub Copilot CLI)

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

Install and log in to the agents themselves first; frag uses their normal homes and logins.

```sh
frag setup    # register frag in the agents: shows every change and asks first
frag          # open the TUI
```

Other commands:

```sh
frag open --agent codex [session]      # open a session, or a new one, in this terminal
frag ls / frag search <text> / frag show <id>
frag import --list                     # older native sessions of this folder
frag reset --plan                      # what a start from zero would delete; --backup DIR does it, after asking
frag doctor                            # versions, formats, registration, protected paths
```

In the TUI press `?` for help, `,` for settings, `n` for a new session and `enter` to open one:
choose Claude, Codex, Agy, Copilot or a crew. `ctrl+]` leaves a running agent and returns to the list.

### Setup

`frag setup` adds frag's MCP server to each agent, lets the agents use frag's reading tools without
asking, links the skills in `~/.agents/skills`, points Claude's memory to `~/.agents/memory` and
turns Codex's own memory off. It backs up each file first. `frag setup --undo` takes back what it
added and leaves what you changed later. Outside setup, frag never writes agent configuration, and
it never changes an agent's transcripts or databases.

Rules files are yours: setup only names agents that do not read `~/.agents/AGENTS.md`.

### Completion for zsh

```sh
frag completions zsh --install     # --uninstall takes it back out
```

Then `tab` completes commands, options, sessions and crews with their names, agents and workspaces. frag asks before it
changes `.zshrc`, which is needed only if zsh has no folder of yours for completions.

### Mouse and clipboard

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

## Crew

A crew is a session in which you talk to one agent, the Coordinator. It does small things itself and
gives larger jobs to its roles, one at a time. Each role is a full agent with its own session, and
may use its own subagents.

Press `n` or open a session, and choose the crew. From the CLI:

```sh
frag crew new "add a --json flag"      # make a crew in this folder
frag crew open <id>                    # its window
frag crew say <id> "also the docs"
frag crew answer <id> <question> once|crew|no [reason]
frag crew ls | log <id> | stop <id>
```

`/roles` in the window changes the agent, model or effort of a role while the crew runs, and turns a role off or on
(`x`), for this crew only; a role that works changes once its work has ended. `s` there saves the roles as a preset. A new crew
starts with the preset you choose in the New session dialog. The settings (`,`, tab Crew) copy, change and remove presets.

The window shows one answer per message and one line per role. `enter` opens the details, `c` the
changes, `/` the commands, `@` the Coordinator's skills and files.

**Modes** hold for every role and can change while the crew works (`shift+tab`):

| Mode | Asks |
|---|---|
| Ask | before edits and commands |
| Edits | before everything but edits in the project |
| Auto (default) | before what is dangerous: deleting, publishing, logins, the system |
| Plan | never edits; reads and proposes |
| Bypass | never; must be confirmed |

A question from any role appears in the window: once, until the crew ends (not in Auto), or no with a reason. Allow
rules you gave Codex, Agy or Copilot yourself apply before frag is asked; `frag doctor` lists them.

**Changes.** In a git project the crew works on your current branch, also with uncommitted changes,
and makes no branches or commits of its own. `/changes` shows what it changed there. Files outside git, such as in `~/.config`,
are not followed: frag has no diff and no undo for them.

**Your own crews** go to `~/.config/frag/config.toml`:

```toml
[crews.small]
mode = "auto"

[crews.small.roles.coordinator]
agent = "claude"

[crews.small.roles.executor]
agent = "codex"
job = "Makes the changes."
access = "write"

[crews.small.roles.tester]
agent = "agy"
job = "Runs the tests."
access = "tests"
run = "after_changes"
```

## Memory

All agents share one memory, plain Markdown notes in `~/.agents/memory`. frag indexes them for
search (keywords, links and age) and offers them to the agents through its MCP tools
(`project_brief`, `memory_query`, `memory_read`, `memory_write`). Short records of finished sessions
stay outside it, in `~/.local/share/frag/memory/episodes`. Secrets are removed before anything is
stored.

Useful commands:

```sh
frag memory merge [--apply]            # bring older memory folders together (reports only)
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
frag workspace join <url> --workspace <id> --projects <project>
frag workspace sync
```

`join` asks for the token; a script gives it on standard input.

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

Keep the server identity and tokens when recovering the same installation. A
restored copy that will live on as another installation needs a new identity and
new tokens. With the new server stopped and clients disconnected, run this
statement on the restored database only:

```sql
WITH expired_web_sessions AS (
    DELETE FROM web_sessions
), revoked AS (
    UPDATE tokens SET revoked_at = now() WHERE revoked_at IS NULL
)
UPDATE server_identity SET id = gen_random_uuid()::text WHERE only_row;
```

Start the new server, log in with the restored admin account, and issue new
workspace tokens. Clients must join with the new tokens
and explicitly share any existing local sessions they want on the new server.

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

| Path | Content |
|---|---|
| `~/.config/frag` | frag's settings and your crews |
| `~/.agents` | rules, skills and memory shared by all agents |
| `~/.local/share/frag` | index, session records, recorded changes, team caches |
| `~/.local/state/frag` | log, and what `frag setup --undo` takes back |

The index holds the text of your sessions, which may include secrets from command output. Keep it out
of version control.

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
