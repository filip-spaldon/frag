# Crew window: reference screens

The agreed look of the crew window (SPEC, "Crew window"). Compare every change of it with captures of the real
TUI beside these screens. `<screen>.txt` is the content, 80x24 unless named; `<screen>.png` is the same screen
with its colors (from the terminal's 16, here Tokyo Night). The interface is English; the messages are the user's.

| Screen | Shows |
|---|---|
| `chat` | the conversation: one answer per turn, roles only as lines below it |
| `card` | a role asks for a permission |
| `detail` | `enter`: everything of one turn |
| `changes` | `enter`, `c`: the files the crew changed, outside files with undo, "also changed" folded |
| `open-items` | what a job left open stays above the line until it is solved or dismissed |
| `quit` | `q` in the list while a crew works |
| `narrow` | 50x30 with a card |
| `roles` | `/roles`: the roles of this crew; `enter` changes one, `x` turns it off or on |
| `commands` | `/` above the input: frag's commands first, then the Coordinator's skills |
