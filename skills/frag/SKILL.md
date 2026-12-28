---
name: frag
description: Use when the user mentions frag, the hub for Claude Code, Codex, Antigravity (agy) and GitHub Copilot sessions - installing or updating it, "old database version", frag setup, missing frag MCP tools, finding or continuing a session in another agent, Solo and crews, roles and presets, shared memory notes in ~/.agents/memory, usage limits, frag.db, team workspaces or a frag-server.
---

# frag

frag opens coding agents as they are installed, keeps one history over all of them, hands sessions from one to another, runs them
together (Solo, crew) and shares notes between them. `frag <command> --help` is right about the syntax of the installed version; this
skill says what help does not.

- Server, workspaces, moving or restoring a server: read [server.md](server.md).
- Crews, roles, Solo, `config.toml`: read [config.md](config.md).

## What only the user does

Some commands ask in a terminal and have no option that answers for the user. Give the user the line to run; do not pipe an answer
into them or fake a terminal.

| Command | Why |
|---|---|
| `frag setup` | changes the agents' own configs; without a terminal it prints the plan, writes nothing and exits 1. Running it that way is a good preview |
| `frag reset --backup DIR` | deletes what old versions left; wants the word `reset` |
| `frag rm <session> --native` | moves the agent's own transcript to the trash |
| `frag memory merge --apply` | asks for each conflict |
| `frag workspace join` | asks for the token (or reads it from standard input). Let the user type it: a token belongs neither on a command line nor in the chat |
| `frag open`, `frag` | need a terminal of their own |
| `frag crew answer`, `frag solo answer` | a yes is the user's; run it only with the answer they gave |

Safe to run yourself: `ls`, `search`, `show`, `usage`, `doctor`, `reset --plan`, `import --list`, `memory search|ls|show|stats`, and
`memory merge` and `memory sweep` without `--apply`.

## Where things are

| Path | Holds | If deleted |
|---|---|---|
| `~/.agents/memory` | shared notes (Markdown) | lost |
| `~/.agents/skills`, `~/.agents/AGENTS.md` | shared skills and rules, the user's | lost |
| `~/.config/frag` | settings, crews, workspace tokens | lost |
| `~/.local/share/frag` | `frag.db`: sessions, titles, links between agents, crews; memory of finished sessions | **lost**, it is no cache |
| `~/.local/state/frag` | log, what `setup --undo` needs | undo no longer works |

The agents' own transcripts stay in their homes. frag never writes them.

## Install, set up, update

```sh
cargo install --locked --git https://github.com/filip-spaldon/frag   # or a binary from the GitHub releases
frag setup      # the user, in a terminal
frag doctor     # which agents are found and registered, unknown formats, protected paths
```

At least one agent must be installed and signed in. Setup skips an agent whose home does not exist yet, so run it again after installing another.
Running agents and an open frag keep what they started with: restart them after setup or an update.

**"old database version N … Run frag reset"**, after an update from 0.10 or older. Nothing is lost yet. The new version starts empty and the old database is set aside, not deleted:

1. Close frag and the agents it started.
2. Make the backup in the layout `reset` compares with (it makes none itself; `DIR` is new and outside both folders):
   ```sh
   mkdir -p DIR && cp -a ~/.config/frag DIR/config && cp -a ~/.local/share/frag DIR/data
   ```
3. `frag reset --plan`, and show the user the list.
4. The user: `frag reset --backup DIR`, then `frag setup`.
5. `frag import --list --all` shows older sessions; `frag import ID` brings one back.

**An agent does not see frag's tools:** `frag doctor`, then `frag setup` by the user, then restart that agent. frag sees agents that are on `PATH` or named in `[agents.<name>] binary`.

## Sessions

```sh
frag search retry limit             # words of the dialog; --all also searches hidden sessions
frag show ID --turns 10-20          # read it before you say it is the one
frag open ID --agent codex          # the user, in a terminal; --message "…" says what to do next
```

In frag's own window the same is `/`, `v` and `enter`. Another agent gets a handoff, not the whole transcript; when the first one returns, its own session goes on with
the news. Not found: `frag index`, then `frag import --list` in the project's folder, because sessions from before frag are not listed by themselves.
With frag's MCP tools use `history_search`, `history_show` and `history_tool_output` instead of the shell.

`frag rm ID` puts frag's record into the trash (`frag reopen ID` brings it back). The agent's own file stays without `--native`.

## Memory

One folder for all agents: `~/.agents/memory`. Look first, then write.

- **Find:** MCP `memory_query`, then `memory_read`; or `frag memory search WORDS`. At the start of work `project_brief` gives the notes and last sessions of the project.
- **Write:** MCP `memory_write` with `title`, `body`, `kind` (`fact`, `decision`, `gotcha`, `procedure`, `rule`), `scope` (`project` or `global`) and `cwd` when you are not in the
  project's folder. To change a note, pass its id in `supersedes`. There is no `frag memory add`; without the MCP tools write the file yourself and run `frag memory reindex`:

```markdown
---
name: "shop: deploy only on Tuesdays"
description: Deployments of shop happen on Tuesdays only.
kind: rule
scope: project:shop
projects: [shop]
tags: [deploy]
pinned: true
---

Deploy shop only on Tuesdays. **Why:** …
```

  Save it as `~/.agents/memory/projects/shop/deploy-only-on-tuesdays.md` (`global/` for what holds everywhere).
- One fact in a note, with its reason. No secrets. A note is found when an agent searches; what must hold in **every** session belongs into `~/.agents/AGENTS.md` or the project's rules file.
- In a folder bound to a team `memory_write` can go to the team. Pass `workspace: "personal"` for what is only the user's.
- **Bring scattered notes together:** `frag memory merge` reports notes of Claude, Codex, OpenCode and older frag versions and their conflicts; the user runs it with `--apply`. The sources
  stay. Then `frag setup`, so that Claude writes there and Codex's own memory is off.
- **Upkeep:** `frag memory ls --stale`, `frag memory sweep` (shows what would be archived), `frag memory stats` (broken links).

## Solo and crews from the shell

```sh
frag solo new "make the page faster" --agent claude   # one agent; it may call the other installed agents for help
frag crew new "make the page faster" --crew default   # a Coordinator with roles
frag solo ls | log ID | say ID "text" | stop ID       # the same for frag crew
frag solo answer ID NUMBER once                       # once | session | no "why"; for a crew: once | crew | no "why"
```

They work in the background; `log` shows questions with their numbers. A question about a used-up limit takes `use-alternative` (another agent) or `wait`. Whom Solo asks is said in the message: "let Codex review it".
`sudo` never runs there outside Bypass: the agent writes the command down for the user.

## Common mistakes

- Deleting `~/.local/share/frag` to make frag faster. See the table; look at `frag doctor` and the log first.
- `frag server init` for a server: read [server.md](server.md) first.
- `frag index --full` as a first step. It reads every transcript again; plain `frag index` is enough for new ones.
- Calling a note in memory a rule every agent follows. See Memory.
