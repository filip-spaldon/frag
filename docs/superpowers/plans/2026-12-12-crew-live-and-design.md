# Crew: live data, no limits, and the agreed design

Why: the console was built from the spec text and does not look like the design; a token budget that
counted cached input paused every crew; quotas and model lists came from stored copies.

Reference for the look: `docs/design/crew/` (PNG and text of every screen).

## Rules
1. **Live only.** What an agent can report (quota, models, efforts, context, state) is asked from
   the agent while frag runs and refreshes by itself. No cache file, no built-in model list, no
   "cached" label. State lives in memory of the process. If a fetch fails the UI says
   `unavailable`; it never shows an older value as current.
2. **No token or time limit.** The user watches the quota in the Crew panel. Tries per task,
   questions per task, stall detection and the agents' own rate limits stay.
3. **The user's choices are stored, facts are not.** `config.toml` keeps presets and role choices.
4. Network and process work never runs on the UI thread. Tests never start a real agent.

## Live sources
| | Quota | Models and efforts |
|---|---|---|
| Claude | OAuth usage API; `rate_limit_event` of a running role | `initialize` control response: `models[]` (`value`, `resolvedModel`, `displayName`, `description`, `supportedEffortLevels`) |
| Codex | `account/rateLimits/read`, `account/rateLimits/updated` | app-server `model/list` (`isDefault`, `hidden`, `supportedReasoningEfforts`, `defaultReasoningEffort`) |
| Agy | `agy -p /usage` | ACP `session/new` `configOptions`: `model`, `thought_level` |

None of these runs a model turn.

## Work packages
- **A. Engine: limits out.** Remove `budget_tokens`, `budget_minutes`, the budget pause, its
  notification and text. Old configs and saved crews that still have the keys load. Count new tokens
  only (input without cache reads, plus output) in all three drivers; context use still includes
  cache. A hung memory pass still ends (stall detection covers it).
- **B. Live service.** One module owns in-memory quota and model catalogs, fetches in the background,
  refreshes while the TUI shows them or a crew runs, and takes the quota events of running roles.
  Remove `usage-cache.json`. The Usage dialog, the New session dialog and the Crew panel read it.
- **C. Console frame.** Header with the state pill, bordered Roles / Tasks / Crew / body / card /
  Message panes, footer keys. `console.rs`, `crew_card.rs`, `crew_input.rs`.
- **D. Chat.** Blocks per role turn with model, effort, task, try and clock; tools with a short
  name, argument and result (`+36 −2`, `✓ 6 passed`, `✗ 1 failed`); rules for frag's events;
  subagents nested; verdict lines. No raw JSON or shell wrapper.
- **E. Dialogs and pickers.** New session and Continue as drawn; model and effort chosen from the
  live catalog, also in the Roles tab and the rate-limit card. No typed model names.
- **F. Plan, Diff, Roles tabs, narrow layout.**
- **G. Verification.** Captures of every screen beside the reference, shown to the user before an
  install; independent review; SPEC, PROGRESS and the frag skill updated.

A and B run in parallel, then C, D and E, then F and G.

## Built-in presets
A preset names an agent, and a model only as far as the agent itself resolves it: Claude aliases
(`haiku`, `sonnet`, `opus`), Codex and Agy an empty model, which means the agent's current default
from its live catalog. The UI shows the resolved name. A stored model that the live catalog no
longer has is shown as `not offered` and must be changed before start.
