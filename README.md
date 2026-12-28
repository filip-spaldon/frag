# frag

A terminal hub for AI coding agents. frag opens **Claude Code**, **Codex**, **Google Antigravity** (`agy`) and
**GitHub Copilot** as you installed them, with your own logins and settings. It keeps one history across all of
them, hands a session from one agent to another, and lets them work together.

![A new session: the folder, who works, the mode](docs/design/crew/start.png)

## What it does

- **One history.** List, search and read the sessions of all agents in one place. The agents can search it too.
- **Any session in any agent.** Go on in another agent with a short handoff. When you return to the first one, its own
  session goes on with the news since then.
- **[Solo](#solo).** One agent works and calls your other agents for help when it needs them.
- **[Crew](#crew).** You talk to a Coordinator, which gives larger jobs to roles, each with its own agent, model and effort.
- **Work in the background.** Agents, Solo and crews go on after you close frag. Inside
  herdr and herdr-app each one gets a tab of its own.
- **Shared skills and memory** in `~/.agents` for all agents. See [Setup](#setup) and [Memory](#memory).
- **Live limits.** What is left of each subscription, asked from the agents themselves.
- **[Team workspaces](#team-workspaces)** (optional): share notes, sessions and crews through your own `frag-server`.

One agent is enough. frag offers those you have installed, and fits crews and Solo to them.

## Requirements

- Linux or macOS (Apple Silicon and Intel)
- At least one agent, installed and signed in: `claude` (Claude Code), `codex` (Codex CLI), `agy` (Antigravity CLI) or
  `copilot` (GitHub Copilot CLI)
- To build from source: a recent stable Rust toolchain (edition 2024) and a C compiler

## Install

```sh
cargo install --locked --git https://github.com/filip-spaldon/frag
```

This builds the current state of `master`, which holds final versions only. Or take a prebuilt binary (Linux `x86_64`, macOS `aarch64` and
`x86_64`) from the [releases](https://github.com/filip-spaldon/frag/releases) and put it on your `PATH`. Beta versions
are marked there as pre-releases; `--tag` builds one of them.

### Upgrade from 0.10 or older

Version 0.11 starts with an empty database and refuses the old one without changing it. To set the old one aside:

1. Copy `~/.config/frag` to `DIR/config` and `~/.local/share/frag` to `DIR/data`.
2. `frag reset --plan` shows what would go. `frag reset --backup DIR` compares it with your copy and does it after you type `reset`.
3. `frag setup` registers frag in the agents. `frag import --list` shows older sessions you can bring back one by one.

With a team, update `frag-server` first, then join each workspace again.

## Getting started

```sh
frag setup    # register frag in the agents: shows every change and asks first
frag          # open the window
```

Press `n` for a new session: choose the folder and who works in it (one agent, Solo or a crew), and type a first message if you like.
`enter` on a session in the list goes on with it, and asks who opens it when nothing runs there.

| Key | In the list |
|---|---|
| `n` / `enter` | new session / open |
| `/` | search all sessions |
| `v` | details and the whole conversation |
| `x` | stop what runs in a session |
| `a` / `d` / `e` | archive / delete / rename |
| `f` / `s` / `tab` | filter / sort / archived, hidden and trash |
| `u` / `,` / `?` | usage / settings / all keys |
| `q` | close the window; what runs goes on |

`ctrl+]` leaves a running agent, Solo or crew and returns to the list. The list shows who has a session with one letter each: `C` Claude, `X` Codex,
`A` Agy, `G` Copilot, `S` Solo, `W` a crew.

## Solo

One agent works as in its own window, and your other agents are at hand. It calls one by itself for a second look at a large or
risky change, or because you ask: "let Codex check the migration". If a skill or tool belongs to only one of
your agents, just name it, and the agent passes the work on.

![Solo: the agents of a session, above the line you write in](docs/design/crew/solo-agent.png)

- `/agent` shows the agents of the session. `←→` chooses a value, `enter` changes it. `enter` on `helper` makes that agent lead.
- `/model` and `/effort` change the leading agent quickly, `/model claude opus` another one.
- A Solo session at rest can go on as a crew, and back: open it with `v`, then `enter`.

From the shell: `frag solo new "add a --json flag" --agent codex`.

## Crew

You talk to the Coordinator. It does small things itself and gives larger ones to its roles, one at a time. Each role is a
full agent with its own session, and may use its own subagents. The built-in crew has a Planner, an Executor, a Tester and a Reviewer.

![The roles of a crew](docs/design/crew/roles.png)

`/roles` changes the agent, model, effort and access of a role while the crew runs, and `x` turns a role off or on. This holds for
this crew only; `s` saves the roles as a preset for new ones. Settings (`,`, tab Crew) edits the presets, or turns crews off.

From the shell:

```sh
frag crew new "add a --json flag"      # a crew in this folder
frag crew ls | open <id> | log <id> | stop <id>
frag crew say <id> "also the docs"
frag crew answer <id> <question> once|crew|no [reason]
```

### In the window of Solo and a crew

The conversation shows short notes on how the work goes, a row for everyone who works, and one answer in your language. `↑` selects, `enter`
opens details, and **How it went** below an answer unfolds into time, tokens, tests and what was not finished.

**Keep writing while they work.** What belongs to the work reaches the one who works. A task of its own waits in line and starts when
the work before it is done.

| Command | Does |
|---|---|
| `/next` | shows what waits; `/next TEXT` puts a task in line |
| `/btw TEXT` | a conversation beside the work: it only reads, and does not disturb |
| `/goal TEXT` | works until TEXT is true; asks after 10 rounds or 500k tokens |
| `/loop 30m TEXT` | repeats a message or a command |
| `/schedule 18:00 TEXT` | sends it later; also `2h`, `tomorrow 9:00`, `daily 9:00` |
| `/changes` | files changed in the git project, with diffs |
| `/usage` | limits of the agents |
| `/context`, `/compact` | how full each context is, and making room |
| `/mode` | what is asked before it happens, also `shift+tab` |
| `/plan`, `/review`, `/init` | the same in every agent |
| `/rename`, `/stop` | names the session, stops the work |

`/` lists all commands, also those of the agent that work here. `@` names a skill, a file or a folder. `ctrl+v` adds an image.

### Modes

They mean the same for every agent and can change while the work goes on.

| Mode | Asks |
|---|---|
| Ask | before edits and commands |
| Edits | before everything but edits in the project |
| Auto (default) | when the agent's own auto mode, sandbox or reviewer wants your word |
| Plan | never edits; reads and proposes |
| Bypass | never; must be confirmed |

A question is a card in the window: yes once, yes until the crew or Solo ends (not in Auto), or no with a reason. Outside Bypass `sudo` never runs: the
agent writes the command down for you. Allow rules you gave Codex, Agy or Copilot yourself apply before frag is asked; `frag doctor`
lists them.

In a git project the work happens on your current branch, also with uncommitted changes. `/changes` follows only files in the project's git; for
files outside it, such as in `~/.config`, frag has no diff and no undo.

## Setup

`frag setup` adds frag's MCP server to each agent, lets Claude and Agy use its reading tools without asking, links the skills in `~/.agents/skills` for
Claude and Agy, points Claude's memory to `~/.agents/memory` and turns Codex's own memory off. It shows every change, asks once and
backs up each file. `frag setup --undo` takes back what it added and leaves what you changed later. Run it again after you
install another agent.

Outside setup frag never writes the configuration of an agent, and it never changes an agent's transcripts or databases. Rules files are
yours: setup only names the agents that do not read `~/.agents/AGENTS.md`.

### A skill for your agents

[skills/frag](skills/frag/SKILL.md) teaches an agent to help you with frag: installing, setup and updates, finding and continuing sessions, crews and
`config.toml`, shared memory, and a `frag-server`. Put it where all agents find it, then ask any of them, for example "bring my notes together with frag":

```sh
git clone --depth 1 https://github.com/filip-spaldon/frag /tmp/frag-skill
mkdir -p ~/.agents/skills && cp -r /tmp/frag-skill/skills/frag ~/.agents/skills/
frag setup    # links it for Claude and Agy
```

### Completion for zsh

```sh
frag completions zsh --install     # --uninstall takes it back out
```

Then `tab` completes commands, options, sessions, crews and workspaces. frag asks before it changes `.zshrc`, which is needed only if
zsh has no folder of yours for completions.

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

## Commands

```sh
frag open --agent codex [session]      # open a session, or a new one, in this terminal
frag ls / frag search <text> / frag show <id>
frag import --list                     # older native sessions of this folder
frag usage                             # limits and local usage
frag doctor                            # versions, formats, registration, protected paths
```

`frag --help` lists all of them.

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
memory notes, workspace instructions and skills, and team sessions. New sessions in a project bound to a workspace are shared by
themselves, without what tools printed; `p` in the list makes one private. You continue a teammate's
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

## Configuration

Settings (`,`) covers most of it. The file is `~/.config/frag/config.toml`:

```toml
[frag]
agents = ["claude", "codex"]     # without it: every agent that is installed
crew = true                      # false turns crews off; Solo stays

[solo]
agent = "claude"
mode = "auto"

[solo.helpers.codex]
effort = "high"

[btw]                            # who answers /btw; without it the agent you talk to
agent = "claude"
model = "haiku"

[crews.small]                    # a preset for new crews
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

## Data locations

| Path | Content |
|---|---|
| `~/.config/frag` | frag's settings and your crews |
| `~/.agents` | rules, skills and memory shared by all agents |
| `~/.local/share/frag` | database, session records, team caches |
| `~/.local/state/frag` | log, and what `frag setup --undo` takes back |

The database holds the text of your sessions, which may include secrets from command output. Keep it out
of version control.

## Status

Early and evolving. The session formats of the agents are undocumented and change between
versions; frag reads them defensively, and `frag doctor` reports what it does not know. The design
is in [SPEC.md](SPEC.md), the changes per release in [CHANGELOG.md](CHANGELOG.md), and all screens of Solo and the
crew in [docs/design/crew](docs/design/crew/README.md).

## Development

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

New work happens on feature branches that merge into `dev` after a local test. Beta releases are
tagged from `dev`. `master` holds final versions only, and final releases are tagged from it. CI
runs the tests and strict Clippy on Linux and macOS for `master`, `dev` and pull requests.

## License

MIT
