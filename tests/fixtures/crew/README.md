Files ending in `-synthetic` contain constructed inputs. The other files contain selected frames from local CLIs in credential-free disposable homes. Some frames are projected onto the fields relevant to the probes. JSONL files with `send` and `receive` record direction relative to the probe client. UUIDs and host paths were replaced and timing values zeroed where retained. The local captures exercise protocol setup and failure paths.

The two `live-turn` fixtures are projected from one authenticated turn in each
CLI. Those probes used disposable homes and read-only mounts of Frag's login
files. The fixtures keep only the agent reply and turn completion.

Phase 2b added projections of an authenticated Antigravity edit update and
Claude's MCP error in plan mode. Paths and IDs use fixture values.
