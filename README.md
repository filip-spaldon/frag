# frag

A terminal session hub for AI coding agents. frag runs **Claude Code**, **Codex** and
**Google Antigravity (`agy`)** in its own agent homes, gives them one shared layer of
instructions, skills, subagents, memory, MCP servers and settings, and keeps a single session
history across all of them. Start a task in one agent and continue it in another, with the
conversation carried over.

## Features

- **One session, many agents.** A frag session is a chain of native sessions. Continue it in
  the same agent (native resume) or transfer it to another one.
- **Transfers with history.** The target agent gets a new native session that already contains
  the dialog, so you see it on screen and the model has it in context. Older turns that do not
  fit the target's budget are summarized. Tool outputs stay available on demand through frag's
  MCP server (`history_search`, `history_show`, `history_tool_output`).
- **Shared layer** in `~/.config/frag` (a git repo of its own): `AGENTS.md` plus per-agent
  overlays, skills, subagents, memory, shared MCP servers (secrets kept in an untracked
  `mcp.local.toml`) and agent settings.
- **Separate agent homes.** frag launches agents with `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and a
  separate Antigravity profile. Your own `~/.claude`, `~/.codex` and `~/.gemini` are only read
  (by `frag setup`) and never written.
- **TUI**: session list with sorting and filters, grouped full-text search, session detail,
  transfer preview with a live progress dialog, a model picker with an effort slider, and a
  settings modal. It adapts to narrow and low terminals.
- **Remembers your choices**: model and effort per session, and the last one used for new
  sessions, including `/model` changes made inside the agent.
- **Curation**: subagent runs, one-shot `-p`/`exec` calls and empty sessions are hidden by
  default (`frag ls --all` shows them). Deletion goes to a trash first.

## Requirements

- Linux or macOS (Apple Silicon and Intel)
- A recent stable Rust toolchain (edition 2024) to build from source
- At least one of: `claude` (Claude Code), `codex` (Codex CLI), `agy` (Antigravity CLI)

## Install

```sh
cargo install --git https://github.com/filip-spaldon/frag
```

Or download a prebuilt binary (Linux `x86_64`, macOS `aarch64` / `x86_64`) from the
[releases](https://github.com/filip-spaldon/frag/releases) and put it on your `PATH`.

## Getting started

```sh
frag setup    # choose agents and what to copy from your own agents
frag login    # log in to frag's home of each agent (separate from your own login)
frag          # open the TUI
```

Other commands:

```sh
frag claude | frag codex | frag agy    # new session here; `frag codex <args>` passes args through
frag resume <id> --agent codex         # continue a session in another agent
frag ls / frag search <text> / frag show <id>
frag doctor                            # versions, formats, protected paths
```

In the TUI press `?` for all keys, `,` for settings, `n` for a new session, `t` to transfer.

## Memory

Out of the box, frag gives Claude, Codex and Agy a shared memory system with zero extra setup:

- **Curated Markdown wiki** in `~/.config/frag/memory/` (git-tracked, pinned by default) plus
  **local session episodes** in `~/.local/share/frag/memory/episodes/` (mode `0700`, outside git).
- **Derived SQLite FTS5 / graph / decay index** inside `frag.db`, with diacritic-insensitive
  matching, `[[wikilinks]]` 1-hop expansion, salience/time decay and automatic secret redaction.
- **Automatic work capture** on interactive agent exit and `frag watch` idle (zero-LLM episode
  plus detached background extraction when enabled), shared across agents via MCP tools
  (`memory_query`, `memory_read`, `memory_write`, `memory_feedback`).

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

## Data locations

| Path | Content | In git |
|---|---|---|
| `~/.config/frag` | shared layer: instructions, skills, memory, MCP, settings | yes, your own repo |
| `~/.local/share/frag/frag.db` | session index, memory index and full-text search | no |
| `~/.local/share/frag/memory/episodes` | auto-captured local session episodes | no |
| `~/.local/share/frag/env/<agent>` | frag's agent homes, including logins and transcripts | no |

The index and agent homes contain full transcripts, which may include secrets from command
output. Keep them out of version control.

## Status

Early and evolving. Native session formats of the agents are undocumented and change between
versions; frag reads them defensively, and `frag doctor` reports format problems. The design
is in [SPEC.md](SPEC.md), the change log in [PROGRESS.md](PROGRESS.md).

## License

MIT
