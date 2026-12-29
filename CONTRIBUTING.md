# Contributing to KitCutBar

Thanks for helping. Small, focused pull requests are easiest to review. For a larger change, open an issue first so we can agree on the approach.

## Set up

You need macOS, Rust, Node.js 18 or later, and the Xcode command line tools.

```bash
npx @tauri-apps/cli@2 dev                         # run the app
node dev/preview.mjs && open dev/preview.html     # only the panel, with sample data
```

Quit an installed KitCutBar first. Only one copy runs at a time.

## Before you open a pull request

```bash
(cd src-tauri && cargo test)
node tests/ui.test.js ui/index.html
```

GitHub runs the same tests and a full build.

## Ground rules

- **When unsure, do nothing.** If KitCutBar can't tell which tab or agent a request belongs to, it must not send an answer.
- **Approvals show everything.** Never offer Approve for a command that is cut off, or in a notification that can't show all of it.
- **Keep `rules.rs` narrow.** A new "Always allow" command needs a test for what it accepts and what it refuses.
- **Ask before changing another tool's files.** Such changes are opt-in, backed up and reversible.
- **Escape everything** that comes from a session file before it reaches the panel.
- **No real sessions in issues, tests or screenshots.** Use made-up data; `dev/preview.mjs` has some.

## Adding an agent

Add a file to `src-tauri/src/adapters/` that turns the agent's session files into `Session` values, register it in `adapters/mod.rs`, and add tests with short, made-up log lines.
