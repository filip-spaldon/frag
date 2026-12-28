# Changelog

Notable changes per release. The design and current behavior are in [SPEC.md](SPEC.md).

## v0.11.0 (2026-12-28)

This version starts with an empty database. The old one stays untouched beside it, and `frag import` brings single
sessions over. Update `frag-server` first, then join each workspace again.

### Added
- **Sessions open in the agents' own homes and windows.** `enter` on a session asks which agent opens it: its own
  session goes on, another agent starts with a handoff (what was asked, done and left open, at most 24 KiB, without
  secrets) and gets what changed when it returns later. `n` starts a new session, with an optional first message.
  The dialog has a field to a row and choices side by side, for keys and the mouse. Its folder is searched as with fzf-tab: a few letters find
  a folder of an earlier session or one below the typed path, and a folder that is not there is offered as a new one.
  `frag open [session] --agent claude|codex|agy|copilot` does the same from the shell.
- **Any one agent is enough.** The built-in crew, the small models behind cards, names and memory, and Solo use the agents you have. A preset with an agent that is not
  here starts with another one in its roles, and the dialog says which. An agent nobody is signed in to is marked, and frag does not choose it by itself.
- **GitHub Copilot is the fourth agent.** It opens sessions, takes over and hands over like the others, leads or helps in a crew and in Solo, and shows its quota in Usage. frag offers the models your subscription allows and
  `auto`, where Copilot chooses; a crew then says which one it took. Sign in with `copilot login`, then run `frag setup`. Without Copilot nothing changes.
- **Agents keep working after frag closes.** `ctrl+]` (`[keys] detach`) returns to the list, `enter` switches back, `x`
  stops an agent, `q` closes only the list and says what goes on. The column State of the list says `works`, `needs you`, `idle`,
  `done` or `open` (in another window). The New session dialog shows the cursor only in the field that takes the keys. An agent that only rests starts again when it has to get news or a
  message, after a second `enter`.
- The list shows with one letter each who has a session: `C` Claude, `X` Codex, `A` Agy, `G` Copilot, `W` a crew. What a crew's Coordinator wrote counts as the crew's:
  its agent has no letter for it and starts anew with a handoff, while the crew goes on.
- `enter` goes straight to the one agent or crew that still runs, also when it only rests. When nothing
  runs it asks whether the crew or which agent opens it (the details, `v`, always ask), and the crew and the agent make room for each other.
- A Claude session that moved to the background, where Claude Code goes on in a new file, stays one session in the list.
- **herdr**: frag opens agents and crews in tabs of their own, named after the session. `enter` on a running session shows its tab, and the list
  shows herdr's states.
- **herdr-app**: agents and crews open in tabs beside frag, and the sidebar shows which of them work, are done or need you. Closing a tab stops
  nothing, `ctrl+]` goes back to frag. From a phone, or with the window closed, they open in frag's own window as before.
- An agent that tells its terminal what it does (Claude Code, Codex and Agy can) is shown by that: `needs you` and `idle` come at once.
- **Solo**: one agent works alone, like in its own window, and can call your other agents for help. It stands beside Claude, Codex, Agy and Crew in the dialog of a new
  session. The agent calls another one by itself for large or risky changes, or when your message asks for it or names something only that one has ("use Claude Design for the page"). The queue, `/btw`, `/goal`, questions, notes and work in the background are
  those of the crew, without roles. The list marks it with `S`. `/agent` changes the agents at any time, `/model` and `/effort` change the agent's own with one line (`/model claude …` those of Claude).
  What the agent says when work in the background ends stands in the chat, too.
  A Solo session at rest can go on as a crew and back: a line in the conversation says when and who works since then, and the list keeps both letters, `W→S`. The head of the window names the agent, its model and effort. It is there also when crews are turned off. Settings → Solo has its start values, and `frag solo` works without the window.
- **New crews**: you talk to a Coordinator, which does small things itself and gives larger ones to roles. A role can be
  Claude, Codex, Agy or Copilot with its own model, effort, access and job. The window shows your messages, one answer to each in
  your language, and the roles as lines with status, time and tokens; `enter` shows the details
  with what the agents think; a long thought folds (`t` or a click). While the crew works they follow what comes as long as you are at the
  end, and a line at the bottom says what is done now.
  - Five modes with the same meaning in every agent: Ask, Edits, Auto, Plan, Bypass. A question of any role is a card in
    the window: once, until the crew ends (not in Auto), or no with a reason. What was refused or failed stays listed until it is solved, and the details say why it was refused.
  - **In Auto the agents decide themselves**, as when you open them alone: Claude with its auto mode, Codex with its sandbox and its reviewer, Antigravity with its sandbox and its mode auto. What they ask you is a
    card, and so is what Codex refused: you can still allow it, and it goes on working meanwhile. frag only keeps the rights of the roles: one that reads changes nothing, and one for tests that changed other files
    is reported. `sudo` and the like never run, outside Bypass: the role writes down the command and you run it.
    The Coordinator finishes what follows from your request and asks at most once, at the end.
  - The conversation shows how the work goes: short notes of the roles with their times, and a row for each role with what it does now, its files with the lines added and
    removed, tests and commits, and below it a row for each of its subagents. A rule sets the answer apart from them, and your messages have their time. When you write again, the notes and the work of the earlier message fold to one line.
    Notes and answer are in the language of your message.
  - Crews can be turned off in Settings, Crew (or `crew = false` under `[frag]`). Their sessions stay in the list and go on in an ordinary agent.
  - `c` shows what the crew changed in the git project, with diffs. Files outside git are not followed. The crew works on the current branch.
    `o` there, or a click on the name of a file in the Work rows, shows the file in your file manager. Over SSH the path is copied.
  - **Write while the crew works.** A message that belongs to the work goes to the role that works, without stopping it. One that is a task of its own waits under `Next`
    and starts by itself, with its own answer, once the work before is done. `a` adds a waiting task to the work, `x` cancels it, `shift+↑↓` moves it, and `/next TEXT` always queues.
    Several tasks in one message are done one after another. After a stop or a failure the queue waits for your `enter`, and it survives a restart.
  - **`/btw`** opens a conversation of its own beside the crew: ask about the work while it goes on. It remembers what you asked, only reads, and the crew does not know of it;
    `ctrl+s` sends its last answer, or what you typed, to the crew. `/btw list` shows older ones. Its agent, model and effort are in Settings → Crew.
  - A crew works in a process of its own, survives a closed terminal, a crash and a restart of the computer, and a
    desktop notification says when it needs you or has answered.
  - `/` lists frag's commands (`/mode`, `/roles`, `/changes`, `/usage`, `/context`, `/compact`, `/rename`, `/stop` and the ones below) and those of the Coordinator's agent that
    work in a crew, such as `/grill-me` of Agy and `/code-review` of Claude. They load with the first `/` and when the Coordinator gets another agent, before any message. Skills are chosen with `@`.
  - `/goal TEXT` lets the crew work until TEXT is done; after 10 rounds or 500k tokens it asks. `/loop 30m TEXT` repeats a message or a command, and
    `/schedule 18:00 TEXT` (also `2h`, `tomorrow 9:00`, `daily 9:00`) sends it later. Each of the three without a text shows what is set, and `x` removes it.
  - `/plan`, `/review` and `/init` work with every agent. `/compact ROLE` or `/compact all` frees the context of other roles too.
    `/rename TEXT` names the session; `/rename` alone lets a model name it with a few key words.
  - `@` names a skill, a file or a folder anywhere in a message, with a list and `tab` completion. `ctrl+v` adds an image
    from the clipboard; terminals with kitty graphics show it below the message. A long pasted text stands in the line as
    `[Pasted text #1 +12 lines]` and goes whole, also when the terminal of a phone types it as keys.
  - Agy opened by frag over SSH uses the sign-in of the desktop, where its keyring runs.
  - A role that works shows what it does now, with a small animation. A question says in one short sentence what the command does and
    shows its start and its keys as buttons; `enter` shows all of it.
  - The plan of a working role shows as a bar with its present step. Below an answer one line says how the work behind it
    went: time, jobs, tokens, tests and what was not finished. `enter` or a click unfolds it: each job leads to its details, what it did not finish unfolds on its own, the
    last row to the whole conversation of the crew. Work that still runs opens the same way. `/context` shows how full the context of each role is, with bars like those of `/usage`, and lets each make room now.
  - Commands, code in answers and diffs have colors and line numbers, Blood too. What the mouse is on stands out, everywhere in frag, with one line below all of it.
  - The line you write in breaks between words.
  - Models show with their whole name, also in Settings → Crew, and a default effort says which one it is.
  - **Lists instead of pages.** `/agent`, `/roles`, `/context`, `/usage`, `/next`, `/changes`, `/btw list` and `/goal` open as short lists above the line you write in, like `/model`, and the conversation stays in sight.
    `/next` alone is new and shows what waits. The whole window is for diffs, details, side conversations and statistics.
  - `/roles` changes the agent, model, effort and other settings of a role in a running crew, and turns a role off or on: `↑↓` choose the role, `←→` the value, `enter` lists what it can be.
    A role that works changes once its work has ended.
  - **Presets of roles**: `s` in `/roles` saves the roles of a crew under a name, and the dialog of a new session offers them; it shows
    which agent plays which role. Settings → Crew copies, changes and removes them.
  - Programs a role leaves running are listed with their output and can be stopped; their results go back to the role.
  - A role whose session is large and has rested for more than 30 minutes starts its next job in a new one, with a short text of what it did,
    instead of sending the whole old session again. The Coordinator always keeps its session.
  - Before a job frag warns when more than 95 % of the agent's quota is used, and offers another agent or to wait.
  - Crews are defined in `config.toml` (`[crews.<name>]`) or in Settings → Crew. `frag crew new|open|say|answer|ls|log|stop`
    works without the window.
- **`frag setup`** registers frag once in the agents' own configs: MCP server, approval of its reading tools, shared
  memory and shared skills. It shows every change, asks, makes backups, and `frag setup --undo` takes it back.
- **One memory for all agents** in `~/.agents/memory`. `frag memory merge [--apply]` brings the notes of frag, OpenCode,
  Claude and Codex together, with a choice for every conflict; the sources stay as they are.
  Its index stays within 16 KB, because Claude reads the start of it in every session: folders with many notes show a count.
- **Teams**: sessions started in a project bound with `frag workspace join --project` are shared by themselves, dialog
  only, filtered for secrets, also after working offline. `p` makes one private and removes it from the server. A
  teammate's session opens as a session of your own that starts with a handoff. Agents get a short project brief,
  search the team's sessions and read the team's skills. Crews are shared read-only.
- **A skill for your agents**, `skills/frag`: with it an agent can help with installing, setup, updates, sessions, crews, memory and a `frag-server`.
- `frag completions zsh --install`: `tab` completes commands, options, sessions, crews, agents and workspaces.
- MCP tools `session_handoff`, `project_brief` and `skill_read`; `history_search` lists sessions without a query and
  covers teammates' sessions with `scope: "team"`.
- `frag reset` starts from zero: it sets the old database aside and deletes what earlier versions left in frag's own
  folders, after it compared every file with your backup (`--backup DIR`) and you typed `reset`. `--plan` only shows the
  list. What the backup does not have stays in a `reset-<epoch>` folder and is named.
- `frag-server`: hardened Docker files, `backup.sh` and `restore.sh`, search over notes and sessions, project briefs.
  `frag server init` writes them for a new server.

### Changed
- **New look of the crew window.** Your messages stand on a soft background of their own, answers, roles and notices have
  room between them, and a rule separates the line you write in. The list "Open" is gone: what was not finished stands in the
  line "How it went" of its answer, and `x` dismisses it there. Messages and answers no longer light up below the mouse, and
  a double click on something that opens no longer marks a word. What roles run in the background has a row; `enter` shows
  its output, `x` stops it.
- A role that writes a project file with `cat > file <<'EOF'` no longer causes a wrong "outside the project" question, a
  question about a skill names the skill, and looking for programs that are not installed no longer counts as a failure.
- frag reads the agents' own homes (the active Omarchy account, else `~/.claude`, `~/.codex`, `~/.gemini`) instead of
  private copies. Only sessions used since the new database are listed; `frag import` lists and brings older ones.
- Settings → Instructions edits `~/.agents/AGENTS.md`.
- Without `[frag] agents` in `config.toml` frag offers every installed one of Claude, Codex and Antigravity (was Claude
  and Codex). `[workspaces] active` is no longer used.
- With `developer_instructions` of your own in Codex's config, a handoff to Codex needs a first message.
- `frag mcp` serves every session, also one started without frag, and finds the project by its folder. It has fewer
  tools with shorter descriptions.
- `frag session share` lost `--mode`, `--topic` and `--include-tools`; `frag session pull` makes a private copy.
- The token for `frag workspace join` is asked for or read from the standard input, no longer an argument.
- Agy quotas come from `agy usage`.
- The Coordinator of a crew is told more clearly what it does itself (a lookup, a few commands, a small edit) and what goes to a role.
- Tables in answers of a crew have straight columns; a wide one breaks inside its columns, and in a very small window it becomes a list.

### Removed
- The old crew with its console, frag branches and settings; a `[crew]` table in `config.toml` is ignored with a notice.
- `frag claude|codex|agy`, `frag login`, `frag render`, frag's private agent homes, and the Settings tabs Skills,
  Subagents, Plugins and MCP: each agent keeps its own.
- Read-write sharing of a session: locks, `frag session lock|unlock|push`.
- MCP tools `history_sessions`, `memory_feedback`, `memory_topic`, `workspace_sessions`, `workspace_session_read`, and
  `frag mcp --session/--workspace`.

### Fixed
- `/btw` may look around with commands that only show something, and answers after a refusal instead of showing `btw only reads, no approvals` as the answer.
- The default model of Agy is shown by its name again after Agy renamed its models, not as `unknown`.
- Failed commands of Codex are marked as failed in the history and count as errors in memory capture.
- Moving a session to the trash can no longer lose a native file when frag is killed meanwhile, and a session deleted
  for good is not indexed again.
- Private sessions of a team folder stay out of other sessions' searches, and their search words never go to the server.
- Note search in a team workspace no longer returns shared sessions as notes.
- `frag watch` shares new sessions of a team folder like the window does.
- After an agent closed or was left, `shift+tab` and capital letters work again in frag's own window in terminals such as herdr.
- An agent that ends no longer flashes its "Resume this session with …" on the screen before the list returns.
- A message the Coordinator never got, for example because its agent had to be signed in first, comes with your next one, and so do results of jobs. Before,
  a "go on" after signing in reached it alone.
- The tokens of a Claude role no longer count its earlier work again after its session was resumed.
- One-off runs of Agy (`agy -p`) no longer stand in the list, like those of Claude and Codex, and neither do conversations of its subagents.
- Moving the last part of a crew's session elsewhere (`m`, `frag attach`) no longer deletes the crew: it is refused, and so is moving a session whose agent runs.
- A question of a role is answered only by a key or click that is meant for it: not by a text a phone pastes as keys, by a key pressed before the question was in sight, or
  while a list or dialog covers it. Bypass goes on only with its own `enter`.
- Ask and Edits no longer let through commands that hid what they do: outputs of `uniq` and the like, options made by the shell, `git` in a foreign repository that starts programs,
  `gh api` with fields, a yes for a pull request of another repository. Reading a login (`.env`, keys, `secrets.json`) asks there, also in the project; `.env.example` does not.
- A yes until the crew ends covers only the folder that stood on the card, and a request of Codex for more rights says which.
- Agents of a crew no longer go on when its process is killed (Linux), and a message or job is no longer lost when that happens at the wrong moment.
- Why something was refused reaches Codex at once, in the turn that asked, and never a later job. A refusal no longer makes it start another turn after it was done, cards of ended subagents go away, and progress shows tests as passed only when all did.
- Many or large images no longer block a crew. A loop ends after its 7 days.
- The changes of a crew do not show the content of a file that a link such as `.env` leads to.
- A Claude session that went on in a new file is found also when it is opened at once, with the results of its last tools. A damaged or rewritten transcript no longer
  removes what was read before.
- What continues a private session stays private in a team's folder. Passwords in the input of a tool no longer reach a handoff.
- Short sessions of Codex and Agy started by frag stay in the list, and a message for a session that is open in a herdr tab is not lost.
- When the Coordinator fails to start, for example without a network, and more messages wait, the crew pauses and says so instead of trying again and again.
- The changes of a crew open at once and load beside the window. Notes whose header holds something like a password keep their other tags and their title in the search.
- Teams: a new session is shared only after all sessions were read, so that what continues a private one stays private; a private part never gets into a shared session, joining again keeps what you left there, another server's notes leave the cache, all notes come at the first sync,
  and withdrawals that still wait are named. `frag server init` overwrites nothing. Update `frag-server` and frag together.
- A refused `/schedule`, `/loop` or `/goal` stands in the line again. `x` on a timer, a click on a role, and `p` in the details act only on what was chosen.
- `R` no longer holds the window up. The native delete shows all its files before it takes a `yes`.
- Notes: two writers at once keep both notes, archiving by a path finds exactly that note, a model replaces only notes of its project that it was shown, and secrets in notes
  no longer reach the index, embeddings or an agent.
- A `config.toml`, token or state file that cannot be read is no longer replaced by an empty one, and changes keep a backup.
- Trash: a session reopened meanwhile is not purged, a transcript written during its move is not lost, and a restore writes only into transcript folders of the agents.
- `frag setup` refuses a config that is a link into `~/.agents` or another file of an agent, and `frag reset` finds links at any depth.
- CI runs on pushes to `dev` and by hand, and a newer push cancels the older run.

## v0.10.0-beta.1 (2026-12-16)

### Added
- **Crew**: frag's own way to run the agents. A Coordinator, Planner, Executor, Tester and
  Reviewer run headless as roles of Claude Code, Codex or Antigravity, with one native session per
  role. The crew console has Chat, Plan, Diff and Roles tabs.
- Change tracking per task in `snapshots`, `git` or `off` mode, with a live diff of the running task
  and file undo behind a typed confirmation.
- Approvals in `auto`, `ask` or `bypass` mode, with session-scoped "always" grants for read
  folders and commands.
- Task levels, role handoffs, rework sent directly to the Executor, checks gated by level and one
  final goal review for hard work. Review-only crews.
- Rate-limit pauses with automatic resume, stall pauses, HEAD-moved cards and a memory pass after a
  finished crew.
- `frag crew` CLI (`ls`, `log --follow`, `run-tasks`) and crew checks in `frag doctor`.
- Old sessions continue as a crew seeded from their history. Crews can be shared to team
  workspaces as read-only snapshots.
- Live quota and model catalog service: quotas, models and efforts come from the agents while frag
  runs. Quota bars with age and reset times; per-turn usage with cache reads.
- `frag <agent>` runs an agent directly in frag's home as a fallback.
- TUI: Markdown rendering, one text field with a cursor everywhere, path search in the crew
  dialog, message box with lists and images.
- Mouse support: clicks, wheel scrolling, drag selection and copy of logical text (OSC 52 and
  clipboard helpers).

### Changed
- Store schema v9 (frag backs the database up before it migrates).
- Crews have no token or time limits and count only new input.

### Removed
- Session transfer between agents.
- The PTY host and agent pass-through; shared workspace sessions open as crews instead of an
  interactive launch.
- The usage cache file.

## v0.8.0 (2026-12-11)

### Added
- **Team workspaces**: `frag-server` hub (PostgreSQL with pgvector, exclusive read-write session
  locks, embedded admin UI with an Assets tab), client sync, publish and auto-capture, workspace
  MCP tools, and the `frag-privacy` firewall crate. Store schema v7.
- TUI workspace switcher, unified session list, and sharing and recovery dialogs.
- Background agents: detach (`ctrl+]`) and reattach, attention marks, and `k` to stop one.
- Agents' side questions stay with their parent session.
- Every agent is told when to use frag's MCP tools.

### Fixed
- Concurrent launches of the same session are refused.
- Personal sessions are never auto-published to wildcard remote workspaces.
- Hardened server auth and RBAC, PostgreSQL TLS and locks, token writes and sync cursors.

## v0.7.0-beta.1 (2026-12-08)

### Added
- macOS support (Apple Silicon and Intel): portable PTY calls, APFS copy-on-write copies, and a
  login Keychain fallback for Claude Code OAuth credentials.
- GitHub Actions CI on Ubuntu and macOS, and prebuilt binaries for Linux x86_64 and macOS
  aarch64 and x86_64 with `.sha256` checksums.

## v0.6.0 (2026-12-06)

### Added
- Usage and quotas (`u` in the TUI, `frag usage`): live subscription quotas from each agent's frag
  home and offline token, session and prompt statistics from `frag.db`.
- Customizable keybindings under `[keys]` in `config.toml` and in Settings → Keys.

## v0.5.5 (2026-12-05)

### Added
- Session rename (`e` in the TUI, `frag rename`).

### Changed
- TUI-launched agents run in a PTY relay while frag keeps the alternate screen.
- Faster agent exit: episode capture syncs the local full-text index only.
- The New session dialog asks only for agent, folder and title.

## v0.5.0 (2026-12-04)

### Added
- Shared memory: curated Markdown notes plus a derived SQLite index (schema v6), automatic episode
  capture, optional LLM extraction and consolidation, MCP memory tools, optional local embeddings,
  `frag memory` CLI and a Memory tab in Settings.
- tmux pane titles follow the session title.

### Changed
- Each Antigravity launch pins its model and keeps its own model and effort.

## v0.2.0 (2026-12-03)

### Added
- Google Antigravity (`agy`) as a supported agent.
- Model and effort remembered per session and per agent.
- Session titles and folders follow renames and `/cd` inside the agents.

### Changed
- Simpler transfer dialog with `native` and `seeded` modes.

### Fixed
- SQLite `IMMEDIATE` transactions, a `0600` database, validated model and effort arguments and
  other hardening.

## v0.1.0 (2026-12-01)

First public release: a terminal session hub for Claude Code, Codex and Google Antigravity with one
session history across agents, transfers with the dialog carried over, and a shared layer of
instructions, skills, subagents, memory, MCP servers and settings.
