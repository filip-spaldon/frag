# Crew TUI design reference

These screens are the agreed look of the crew list, dialogs and console. Build and review crew UI
against them, not against a text description. They are frozen frames of the Claude design
"frag TUI" (rows "frag Crew"), about 160x40 cells; `narrow` is 64 columns wide.

- `<screen>.png`: the look (colors, borders, spacing, emphasis).
- `<screen>.txt`: the same content as text. `~` alone marks a fill: what follows is right-aligned,
  or the line is a rule. `HDR`, `BODY`, `CARD`, `FOOT` name the region.

| Screen | Shows |
|---|---|
| `list` | session list, State column, a crew that needs you, the toast |
| `new`, `preset`, `continue` | New session, saving a preset, continuing a native session |
| `route`, `clarify`, `console`, `done` | Chat: routing, an answered question, a failed test, the report |
| `question`, `approve`, `rate`, `approvals` | cards: question, approval, rate limit, `/approvals` picker |
| `model`, `roles` | Roles tab with the model and the agent picker |
| `plan`, `diff`, `git` | Plan tab, Diff tab with snapshots and in git mode |
| `narrow` | the console in a narrow terminal |

## Decisions that override the drawings

- Crews have no token or time limit. Tokens (without cache reads) and time are plain figures.
- Every figure, model and effort is live from the agent (see the plan in
  `docs/superpowers/plans/2026-12-12-crew-live-and-design.md`). The names drawn here are samples.
- Nothing resumes a native session; "Continue as crew" seeds the crew from frag's history.
- Colors come from the 16 terminal colors in `src/tui/theme.rs`; the PNGs use Tokyo Night.
- A notification toast is the desktop's `notify-send`, not a widget in the TUI.
