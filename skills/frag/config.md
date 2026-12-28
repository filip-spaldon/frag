# Crews, Solo and config.toml

`~/.config/frag/config.toml`. The user can change all of this in the window: `,` then Crew or Solo. When you edit the file, copy it beside itself first and
keep the rest as it is. A running session keeps its roles; `/roles` (crew) and `/agent` (Solo) change those. A new session reads the file.

```toml
[frag]
agents = ["claude", "codex"]     # without it: every one that is installed
crew = true                      # false turns crews off; Solo stays

[solo]
agent = "claude"                 # who leads
mode = "auto"
[solo.helpers.codex]             # values for one that helps; all other agents are helpers anyway
effort = "high"

[crews.default]                  # this name replaces the built-in crew, any other one is a further preset
mode = "auto"                    # ask | edits | auto | plan | bypass

[crews.default.roles.coordinator]   # required; takes no access and no run
agent = "claude"

[crews.default.roles.executor]
agent = "codex"
job = "Makes the changes."
access = "write"                 # read | tests | write
run = "on_request"               # on_request | after_changes

[crews.default.roles.tester]
agent = "codex"
effort = "low"                   # model and effort left out: the agent's default
job = "Runs the tests."
access = "tests"
run = "after_changes"
```

- A `[crews.default]` table is the **whole** crew: roles it does not name are gone. To change one role only, let the user do it in the settings, or write all roles.
  Removing the table brings the built-in crew back (Coordinator, Planner, Executor, Tester, Reviewer).
- Take names of models and efforts from the agent (`/roles` or `/model` in the window lists them live), never from memory.
- Errors in the file: `frag doctor`, or the tab Crew.

## Which mode

| The user wants | Mode |
|---|---|
| to see each edit and command | `ask` |
| no questions about edits in the project, but about commands | `edits` |
| the agents to decide, with questions only where they want a word | `auto` (default) |
| a plan without edits | `plan` |
| no questions at all | `bypass`; frag asks for a confirmation, and nothing stops a bad command. Warn, and let the user turn it on |

"Never ask me about edits" is `edits` or `auto`, not `bypass`. Allow rules the user gave Codex, Agy or Copilot themselves apply before frag is asked; `frag doctor` lists them.
