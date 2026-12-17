# ante-freehand

A minimal Freehand-style coding agent TUI built on `ante-sdk` and `ratatui`.

It starts an Ante session with a short system prompt and the `Bash` tool, lets you switch LLM providers and models from the terminal, and opens the prompt in your external editor.

## Requirements

- Rust 1.88 or newer
- `ante` on `PATH` with at least one configured provider

## Run

```sh
cd examples/ante-freehand
cargo run
```

To pick a provider, model, or permission mode at startup:

```sh
cargo run -- --provider anthropic --model claude-opus-5-5 --permission-mode yolo
```

## Keys

- `Enter`: Send prompt (or steer while a turn runs)
- `Shift+Enter`, `Alt+Enter`, `Ctrl+J`: Insert a newline
- `Ctrl+G` or `Ctrl+X Ctrl+E`: Edit the current prompt in `$VISUAL` or `$EDITOR`
- `Alt+P`: Open the provider and model picker
- `Ctrl+O`: Toggle full tool output
- `PgUp` / `PgDn`: Scroll the transcript
- `Esc`: Interrupt the active turn, or clear the prompt when idle
- `Ctrl+C`: Interrupt the active turn, or quit when idle

## Commands

- `/provider [id]`: Open the provider picker or switch to a catalog provider
- `/model [id]`: Open the model picker or switch to a model on the active provider
- `/editor`: Open the current prompt in `$VISUAL` or `$EDITOR`
- `/clear`: Start a fresh session
- `/help`: Show keys and commands
- `/quit`: Exit
- `!command`: Run a shell command directly
