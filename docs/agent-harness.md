# Agent harness and workspace server: plan

Status: not started. Written 2026-11-29 as a plan to come back to; nothing
here is built yet. It follows on from [agent-workspace.md](agent-workspace.md),
whose steps 1–5 are done.

## Why

Today hx-workspace embeds Claude Code as a terminal program and learns what
it does from the side:

- **Status** (working, waiting, idle) comes from Claude hooks calling `hxw`
  (`set-tab-title.ps1`, `notify.ps1`, `hxw-status.ps1`).
- **Which repos an agent touches** comes from the `Edit|Write` hook running
  `ucn-task pair <file>`, and on resume from scanning the transcript.
- **Restore** works because a SessionStart hook registers
  `claude --resume <id>` with `hxw restore-as`.
- **The overview** reads up to 300 transcripts (536 MB in total) to find
  each session's title, task and edited folders.
- **Workspace rules** are spread over `ucn-task.ps1`, `commands.ps1`,
  `repos.txt` and the overview provider, each started as its own process.

It works, but every fact is inferred after the event, and every flow is a
separate script.

Two changes would replace the inference with structure:

1. **Drive agents through a protocol instead of a terminal.** The window
   then gets events: messages, tool calls, edits as diffs, and permission
   requests.
2. **Give each workspace one long-running server** that owns its knowledge
   and rules. The window then asks it for panels, pickers and pane rules,
   instead of running a script per key.

## What exists to build on

Check each of these again before starting; they change quickly.

- **Agent Client Protocol (ACP)**, from Zed. JSON-RPC over stdio between an
  editor (client) and a coding agent:
  - The agent streams session updates: message chunks, tool calls and their
    status, plans, and file edits as diffs.
  - It asks the client for permission.
  - The client can serve file reads and writes, and run terminals.
  - There are Rust and TypeScript libraries.
- **Agents speaking ACP:**
  - Claude Code, through an adapter built on Anthropic's Claude Agent SDK.
  - Gemini CLI, natively.
  - Codex and others, through adapters.
- **Claude Agent SDK** (TypeScript, Python): Claude Code's agent loop as a
  library, with tools, MCP servers, settings, skills, hooks and sessions,
  but no terminal UI. Find out how it authenticates and how it is billed on
  the plan in use before relying on it.
- **Open-source agents** to study or embed:
  - Codex CLI is written in Rust (its crates could live in the fork) and has
    a JSON-RPC server mode.
  - OpenCode runs as a server with an HTTP API.
  - Goose and Aider are other options.
- **Model Context Protocol (MCP)**, already used for the Uniconta server:
  tools and resources that agents (and other clients) can call.
- **In this fork:**
  - the `hxw` control socket and its JSON protocol (`helix-workspace/src/lib.rs`);
  - the panel provider protocol (`helix-workspace/src/panel.rs`);
  - `ucn-overview` (`env/ucn-task/overview`), a long-running provider that is
    already half a workspace server;
  - gpui-cn's composer and markdown components, for a transcript view.

## Target architecture

```
            ┌───────────────────────── hx-workspace (window) ─────────────────────────┐
            │  panes: terminals, Helix (hx-pane), agent views     session bar, panels  │
            └──────┬───────────────────────────────┬───────────────────────────┬──────┘
                   │ ACP (stdio)                   │ workspace protocol        │ hxw socket
                   ▼                               ▼ (JSON-RPC)                │ (control)
             agent adapters               workspace server  ──────────────────┘
             (Claude via Agent SDK,       (one per workspace: repos, tasks,
              Codex, Gemini)               sessions, rules, commands)
                   │                               │
                   └────────── MCP ────────────────┘  services agents can call
```

- **The window stays general.** It knows panes, agents (as ACP sessions),
  panels, pickers and keys. It knows nothing about Uniconta or a workspace's
  repos, as now.
- **Agents are panes of a new kind:** a native transcript, a composer,
  permission dialogs, and diffs that open in Helix panes. The session card
  is fed by ACP events instead of hooks.
- **The workspace server** is configured per workspace in the window's
  config:

  ```json
  "workspace-server": { "command": ["..."] }
  ```

  It is started once and kept running, as panel providers are now. It
  receives the window's agent events and answers with what to do.
- **Agents call workspace services over MCP:** task lookups, recordings, or
  "open this repo beside me". The workspace server can expose those itself.
- **`hxw` stays** as the scriptable control surface. The server uses it, or
  the same requests over its own connection.

## The workspace protocol (draft)

JSON-RPC 2.0 over stdio, like LSP and ACP: requests have ids, notifications
don't. The window is the client. Capabilities are negotiated at
`initialize`, so a server implements only what it needs.

Window to server:

| Method | Kind | Purpose |
| --- | --- | --- |
| `initialize` | request | Versions and capabilities, both ways. |
| `agent/event` | notification | ACP session updates, forwarded with the pane and session id. |
| `pane/opened`, `pane/closed`, `focus/changed` | notification | What the window shows. |
| `panel/*` | request | The current panel protocol (refresh, query, select, key), moved under JSON-RPC. |
| `picker/items`, `picker/choose` | request | Pickers (sessions, commands, recordings) served by the server instead of scripts. |
| `action/run` | request | A key binding mapped to a server action, with the focused pane. |
| `session/restore` | request | What to start for a saved pane, instead of `restore-as` hooks. |

Server to window (requests the window answers, so no socket is needed):

| Method | Purpose |
| --- | --- |
| `pane/spawn`, `pane/show`, `pane/park`, `pane/focus`, `pane/close`, `stack/*` | Today's `hxw` requests. |
| `session/update` | Card fields: title, repo, summary, status, attention. |
| `panel/tree`, `panel/detail`, `notice` | Today's panel messages. |

Pane rules then become server code, not hook scripts. "When agent A edits a
file in repo R, make sure A's `repos` stack has a Helix pane on R, with
lazygit parked" is a handler for `agent/event` (tool call: edit) that sends
`pane/spawn`.

## Phases

Each phase is useful on its own, and the current flow keeps working until
the phase that replaces it is done.

### 1. ACP proof of concept

- In hx-workspace: an `AgentPane` (a new `PaneView` kind) that runs an ACP
  agent, draws its messages and tool calls, takes input in a composer, and
  answers permission requests with a dialog.
- Run Claude through its ACP adapter.
- **Done when:** a real task can be run end to end in it. Write down what
  Claude Code features are missing compared with its terminal UI (slash
  commands, skills, plugins, hooks, `/resume`, images, statusline).
- **Decide:** whether ACP plus the Claude adapter covers enough. If not,
  stop here, or look at the Agent SDK directly, or at Codex.

### 2. Agent events drive the window

- Session card status, attention and summary come from ACP events, not
  hooks.
- Edits reported in tool calls open repo pairs, through the same rules
  `Use-PairHxw` has today. They can stay in PowerShell for now, called with
  the event.
- Restore resumes ACP sessions directly.
- **Done when:** the Claude hooks that only exist to feed hx-workspace
  (`hxw-status.ps1`, and the `hxw` parts of `set-tab-title.ps1`,
  `set-tab-summary.ps1`, `notify.ps1` and `ucn-task hook`) are no longer
  needed for agent panes.

### 3. Workspace protocol, with `ucn-overview` as its first server

- Define the protocol above in a shared crate (like `helix-pane-protocol`).
- Move the panel protocol under it.
- Grow `ucn-overview` into the work environment's workspace server: overview
  panel, session list (from its own index fed by `agent/event`, instead of
  scanning transcripts), command and recording pickers, and pane rules.
- **Done when:**
  - Ctrl+Alt+O, Ctrl+Alt+S, Ctrl+Alt+P and Ctrl+Alt+R are served by the
    workspace server.
  - Repo pairing runs in it.
  - `ucn-task.ps1` keeps only what WezTerm still needs.

### 4. Services over MCP

- The workspace server exposes MCP tools for agents: the task phase for a
  key, recordings for a task, opening a repo or a file in the agent's tab.
- **Done when:** an agent can ask for its task's phase or open a file beside
  itself without a bespoke script.

### 5. More agents, and cleanup

- Codex and Gemini panes through ACP, with the same card and rules.
- Retire the WezTerm path in `ucn-task.ps1` once it is no longer used.
- Document the workspace protocol well enough for another workspace to
  write its own server.

## Open questions

- **Authentication and billing:** how the Claude Agent SDK and its ACP
  adapter authenticate, and whether that suits the plan in use. Settle this
  before phase 1 goes beyond a test.
- **Feature parity:**
  - Which Claude Code features depend on its terminal UI and would be lost:
    slash commands, `/compact`, plan mode, statusline, the transcript format
    other tools read.
  - Whether skills and plugins load the same through the SDK.
- **Transcripts:** whether sessions run through the SDK still write the
  `~/.claude/projects` transcripts the overview and `claude --resume` use,
  and whether a session can move between the terminal UI and an agent pane.
- **Where agents run:** in the window, or in the workspace server, which
  forwards events. Running them in the server keeps the window simpler and
  lets agents outlive a window restart, but makes the server mandatory for
  agent panes.
- **Embedding versus spawning:** Rust crates (Codex) inside the fork, or
  every agent as an ACP subprocess. Subprocesses keep the fork general and
  are the default.
- **Protocol home:** whether the workspace protocol lives in this fork, or
  in a crate a workspace server can depend on without the whole fork.

## Risks

- ACP and the adapters are young; their APIs may change under us.
- A native transcript and composer is a lot of UI to build and keep up.
  gpui-cn's composer and markdown help, but it is still the biggest piece.
- Two ways to run agents (terminal and ACP) will coexist for a while, and
  every rule has to work for both until the terminal path goes.
