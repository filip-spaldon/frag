# Crew window: reference screens

The agreed look of the crew window (SPEC, "Crew window"). Compare every change of it with captures of the real
TUI beside these screens. `<screen>.txt` is the content, 100 columns wide unless named; `<screen>.png` is the same
screen with its colors (the terminal's 16 and the soft background of the user's messages, here of a warm dark theme).
The interface is English; the messages are the user's.

The screens are what frag draws. After a change of the look write them again:

```
mkdir -p /tmp/screens
COLORTERM=truecolor FRAG_SCREENS=/tmp/screens cargo test --offline --lib -- --ignored --exact tui::tests::crew::screens
```

Each file there holds the rows of one screen as runs of `[text, foreground, background, modifiers]`.

## Conversation

| Screen | Shows |
|---|---|
| `new` | New crew |
| `works` | A role works |
| `works-without-a-plan` | A role works without a plan |
| `chat` | Notes, work of the roles and the answer |
| `summary` | After long work |
| `summary-open` | How it went, unfolded |
| `not-finished` | Something was not finished |
| `not-finished-open` | The same, unfolded |
| `later` | Not finished, after more messages: notes and work folded |
| `selected` | Chosen with ↑ |
| `background` | Runs in the background |
| `image` | Image and loaded skills |
| `waiting` | Next message waits, an error |
| `queue` | A message that was added to the work, one that is being judged, and the tasks that come next |
| `btw` | /btw: the conversation beside the crew |
| `btw-list` | /btw list: the earlier ones |
| `paused` | Paused |

## Questions

| Screen | Shows |
|---|---|
| `card-command` | Command |
| `card-edit` | Files |
| `card-skill` | Skill |
| `card-network` | Network |
| `card-refuse` | No, say why |
| `cards` | More questions wait |
| `card-long` | Long command |
| `card-whole` | Long command after enter |
| `card-quota` | Quota used up |
| `card-quota-warning` | Quota nearly used up |
| `card-rounds` | Three rounds |

## Commands and mode

| Screen | Shows |
|---|---|
| `commands` | / commands: frag's, then the agent's |
| `names` | @ skills and files |
| `mode` | /mode |
| `bypass` | Bypass asks first |
| `usage` | /usage |
| `usage-agent` | The statistics of one agent |
| `context` | /context |
| `next` | /next: the tasks that wait |
| `goal` | /goal, /loop and /schedule: what the crew goes on with by itself |
| `card-goal` | The goal is not met after its rounds |

## Details and changes

| Screen | Shows |
|---|---|
| `detail-turn` | All of one message |
| `detail-works` | A job at work |
| `detail-job` | All of one job |
| `detail-background` | Background output |
| `changes` | Changes |
| `diff` | Diff |

## Roles

| Screen | Shows |
|---|---|
| `roles` | /roles |
| `roles-change` | A change waits for the role |
| `roles-model` | The models of the chosen role |
| `roles-more` | What else a role has |
| `role-form` | The job of a role |
| `roles-preset` | `s` saves the roles as a preset |
| `roles-narrow` | On a phone, 46 columns |
| `settings` | Settings, Crew |

## Solo

| Screen | Shows |
|---|---|
| `solo-start` | New session with one agent and those it can call |
| `solo-works` | The agent works with a subagent |
| `solo-answer` | Its answer, after another agent had a look |
| `solo-agent` | /agent |
| `solo-model` | /model |
| `solo-turned` | The session became a crew |
| `solo-settings` | Settings, Solo |

## Around the window

| Screen | Shows |
|---|---|
| `list` | Session list |
| `start-folder` | New session: the search for its folder, and the offer to create it |
| `start` | New session with a crew, and the presets to choose from |
| `start-preset` | Another preset is chosen |
| `quit` | Closing frag |
| `narrow` | Narrow, 50 columns |
