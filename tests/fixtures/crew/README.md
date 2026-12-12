Files ending in `-synthetic` contain constructed inputs. The other files contain selected frames from local CLIs in credential-free disposable homes. Some frames are projected onto the fields relevant to the probes. JSONL files with `send` and `receive` record direction relative to the probe client. UUIDs and host paths were replaced and timing values zeroed where retained. The local captures exercise protocol setup and failure paths.

The two `live-turn` fixtures are projected from one authenticated turn in each
CLI. Those probes used disposable homes and read-only mounts of Frag's login
files. The fixtures keep only the agent reply and turn completion.

Phase 2b added projections of an authenticated Antigravity edit update and
Claude's MCP error in plan mode. Paths and IDs use fixture values.

`claude-models-live.json` and `codex-models-live.json` are shortened model lists and
`agy-models-live.tsv` is the whole output of `agy models`, all without a login; the `hidden-model` row of the Codex list is constructed.

The three `context-live` files project authenticated turns from disposable,
credential-mounted jails onto usage and window fields. Claude's second result
keeps its cumulative model counts to test that the context sample uses the
latest prompt. Codex keeps both last and total usage. Antigravity keeps its
initial and final ACP context updates and the prompt response usage.
