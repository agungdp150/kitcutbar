<p align="center"><img src="docs/social-preview.png" alt="KitCutBar: the panel listing three coding agents, one of them waiting for approval" width="860"></p>

<h1 align="center">KitCutBar</h1>

<p align="center">A macOS menu bar app that watches your AI coding agents and tells you when one needs you.</p>

<p align="center">
  <a href="https://github.com/agungdp150/kitcutbar/actions/workflows/ci.yml"><img src="https://github.com/agungdp150/kitcutbar/actions/workflows/ci.yml/badge.svg" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-ff5c8a" alt="MIT license"></a>
  <img src="https://img.shields.io/badge/platform-macOS-845cff" alt="macOS">
  <img src="https://img.shields.io/badge/built%20with-Tauri%202%20%2B%20Rust-ff9f0a" alt="Tauri 2 and Rust">
</p>

If you run several coding agents at once, you end up cycling through terminals to find the one that stopped to ask a question. KitCutBar puts them all behind one cat in the menu bar. It works with **Claude Code**, **Codex CLI**, **Gemini CLI** and **Qwen Code**.

> **Early version (0.1).** It's developed on macOS 26 on Apple silicon and hasn't been tested on older versions or Intel Macs. There's no download yet, so you build it yourself.

## What it does

| | |
|---|---|
| <img src="docs/approve.png" width="260" alt="Approval dialog showing the full command"> | **Approve or deny from the panel.** You see the full command first. Approving covers that one action. *Always allow* remembers one exact command in one exact folder, and only for tests, linting, builds and read-only git. |
| <img src="docs/today.png" width="260" alt="Today view with finished runs"> | **Look back on the day.** What each agent finished, what failed and how long it took. |
| <img src="docs/menu-bar.png" width="260" alt="Menu bar tab listing hidden and visible icons"> | **Tidy the menu bar.** Tuck other apps' icons behind one small button, search them, and save sets as profiles. |

It also:

- **keeps a list to review:** finished, failed and unconfirmed runs stay until you open or dismiss them
- **warns about shared files:** you hear about it when two agents edit the same file within 30 minutes
- **shows status on the cat:** orange with a number when agents are waiting, blue when there is something to review, green while they work
- **jumps to an agent's terminal tab** with one click
- **notifies you** when an agent finishes, fails, needs input or looks stuck. Those that need an answer are marked ✋ *Action needed*. Click to go to its terminal, or approve and deny requests right there
- **stays quiet** when you're already looking at that agent's Terminal tab
- **shows usage limits and reset times** where the agent records them, one set per account if you use several
- **opens over fullscreen apps** and on every Space, in light or dark

| Shortcut | Action |
|---|---|
| <kbd>⌃</kbd><kbd>⌥</kbd><kbd>K</kbd> | Open or close the panel |
| <kbd>⌃</kbd><kbd>⌥</kbd><kbd>J</kbd> | Go to the agent that has waited longest |
| <kbd>⌘</kbd><kbd>↩</kbd> | Review the request on screen, then approve it |
| <kbd>⌘</kbd><kbd>⌫</kbd> | Deny the request on screen |

## Install

You need macOS, [Rust](https://rustup.rs), [Node.js](https://nodejs.org) 18 or later, and the Xcode command line tools (`xcode-select --install`).

```bash
git clone https://github.com/agungdp150/kitcutbar.git
cd kitcutbar
npx @tauri-apps/cli@2 build --bundles app
cp -R src-tauri/target/release/bundle/macos/KitCutBar.app /Applications/
open /Applications/KitCutBar.app
```

Then click the cat. There's no Dock icon.

macOS asks for permission when a feature needs it, and everything else works without it:

| Permission | Needed for |
|---|---|
| Notifications | Alerts, and answering from them |
| Accessibility | Hiding menu bar icons; answering Codex and Gemini prompts |
| Automation (Terminal) | Jumping to a tab; reading and answering prompts in Terminal.app |

<details>
<summary><b>Keep permissions after rebuilding</b></summary>

By default the app is signed without a certificate, so macOS sees every build as a new app and forgets the Accessibility permission. To avoid that, create a self-signed *Code Signing* certificate in Keychain Access (Certificate Assistant → Create a Certificate), then build with its name:

```bash
APPLE_SIGNING_IDENTITY="Your Certificate Name" npx @tauri-apps/cli@2 build --bundles app
```
</details>

## What each agent supports

| | Claude Code | Codex CLI | Gemini CLI | Qwen Code |
|---|:-:|:-:|:-:|:-:|
| Live status and history | ✅ | ✅ | ✅ | ✅ |
| Approve from the panel | ✅ any terminal | Terminal.app | Terminal.app | ✅ any terminal |
| Approve from the notification | ✅ any terminal | Terminal.app | Terminal.app | ✅ any terminal |
| Usage limits | ✅ opt-in | ✅ | – | tokens only |
| Stuck alert | ✅ | ✅ | – | – |

**Known limits**

- A notification's buttons appear when you hover it and click *Options*. macOS can cut a long command short there, so *Review* opens it in full. A request with hidden characters, or one too long to show, can be denied from the notification but not approved.
- For agents inside an IDE, KitCutBar brings the IDE forward but can't choose the window.
- Qwen waits for KitCutBar before showing its own prompt. It appears when you open that terminal, or after 100 seconds.
- macOS has no API for moving menu bar icons, so KitCutBar drags them for you and the pointer moves for about a second. Quitting brings every icon back.
- Claude accounts are found in `~/.claude-<name>` folders. If you use a Codex account switcher, Usage shows only accounts saved in `~/.codex/auth-<name>.json`. Without saved profiles, Usage finds Codex accounts in `~/.codex-<name>` folders and recent sessions.
- The shared-file warning sees edits made with an agent's own edit tools, not files changed by shell commands. Gemini isn't covered.
- An agent that goes quiet without recording a result is shown as *Not sure*, never as finished.
- Clock and Control Center can't be hidden.

## Privacy and safety

KitCutBar reads the session files your agents already keep on your Mac. To tell accounts apart it reads the account id, and nothing else, from Codex's login files and Claude's `.claude.json`. It has no account, no analytics and no network code of its own. Its history stays in `~/Library/Application Support/com.agungdp150.kitcutbar/`. The History tab drops runs after a day; the Today totals are kept for 90 days.

It changes another tool's settings only when you turn on one of these, and it keeps a backup next to the file:

| Switch | What it adds |
|---|---|
| Claude Code approvals | One `PermissionRequest` hook in your Claude settings |
| Qwen approvals | One `PermissionRequest` hook in your Qwen settings |
| Claude usage → Connect | A status line command that keeps your existing status line |

Turning the switch off removes the change. To report a security problem, see [SECURITY.md](SECURITY.md).

## How it works

| Agent | What KitCutBar reads |
|---|---|
| Claude Code | `~/.claude*/sessions/*.json`, `~/.claude*/projects/**/*.jsonl` |
| Codex CLI | `~/.codex*/sessions/**/rollout-*.jsonl` |
| Gemini CLI | `~/.gemini/tmp/**/logs.json` |
| Qwen Code | `~/.qwen/projects/**/chats/*.jsonl` |

A Rust core reads these every few seconds and sends the result to a single-page panel. Approval requests from Claude and Qwen arrive through their hooks over a local socket. Codex and Gemini prompts are read from the Terminal tab and answered with a keystroke, only when the tab is certain and the prompt hasn't changed.

```
ui/index.html            the panel
src-tauri/src/
  adapters/              one file per agent
  engine.rs, inbox.rs    status, history, the list to review
  notify.rs              notifications and their buttons
  hooks.rs, terminal.rs  approvals
  rules.rs               what "Always allow" accepts
  menubar.rs, panel.rs   menu bar group and the floating panel
dev/preview.mjs          the panel with sample data, in a browser
```

## Contributing

Bug reports, ideas and pull requests are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md). You can work on the panel without building the app:

```bash
node dev/preview.mjs && open dev/preview.html
```

**Next up:** helper agents grouped under the agent that started them.

## License

[MIT](LICENSE). Agent names and logos belong to their owners and are used only to identify them. KitCutBar isn't affiliated with or endorsed by them.
