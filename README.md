<div align="center">

# RCP: Remember Context Protocol

**Durable, local memory for coding agents, restored at the lifecycle boundaries where context is lost.**

[![CI](https://github.com/getpier-dev/rcp/actions/workflows/ci.yml/badge.svg)](https://github.com/getpier-dev/rcp/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/getpier-dev/rcp?label=release&color=2ea44f)](https://github.com/getpier-dev/rcp/releases/latest)
[![License: Apache-2.0](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)
[![Protocol](https://img.shields.io/badge/protocol-RCP%200.1-6f42c1.svg)](SPEC.md)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg?logo=rust)](https://www.rust-lang.org)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey.svg)](#install)
[![Claude Code](https://img.shields.io/badge/Claude%20Code-adapter-d97757.svg)](#claude-code)
[![Codex CLI](https://img.shields.io/badge/Codex%20CLI-adapter-10a37f.svg)](#codex-cli)
[![Cursor](https://img.shields.io/badge/Cursor-adapter-555555.svg)](#cursor)
[![Antigravity](https://img.shields.io/badge/Antigravity-adapter-4285f4.svg)](#antigravity)
[![OpenCode](https://img.shields.io/badge/OpenCode-adapter-211e1e.svg)](#opencode)
[![No MCP](https://img.shields.io/badge/MCP-not%20required-success.svg)](#how-it-works)

[Spec](SPEC.md) · [Schema](schemas/rcp-0.1.schema.json) · [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md)

</div>

---

Agents forget. A rule you gave an hour ago drops out of a compaction summary, a
subagent starts without it, a new session or a different tool starts from zero.
RCP keeps what you **deliberately** asked agents to remember in a local record you
confirmed, and hands it back exactly when it matters: after compaction, on
restart, to a delegated agent before it starts, at handoff, and across tools.

> **Example.** You tell an agent *"Keep track of failed approaches in this repo."*
> The conversation is compacted and the rule falls out of the summary. With RCP the
> rule lives in a record you confirmed, and the `SessionStart(compact)` hook puts it
> back before the next model turn. A subagent gets the rules scoped to it, under its
> own identity. Tomorrow, a Codex session in the same repo starts with the same rule
> and the checkpoint Claude Code left behind.

## Highlights

- **Local only.** No account, no cloud service, no model API key. One foreground
  process per user (`rcpd`), a private local socket, SQLite.
- **Open wire contract.** JSON-RPC 2.0, [versioned spec](SPEC.md) and
  [JSON Schema](schemas/rcp-0.1.schema.json). Storage is not part of the contract; an
  [independent client](crates/rcp-probe) is built from the spec alone.
- **Native, no MCP.** Memory reaches the model through lifecycle hooks; the model
  writes back with ordinary shell commands. Each `<rcp-memory>` block explains RCP
  and names the exact command, so nobody has to prompt for it.
- **Never silently drops a rule.** Packets are budgeted; overflow becomes references
  with `complete: false`. No embeddings, no summarisation model.
- **Honest about gaps.** A missing reason stays `null`. An outage, an unlinked child
  or a usage limit that cut a session off is reported, never papered over.
- **Fast.** About 3 ms per hook including process spawn.
- **Works across tools.** Claude Code, Codex CLI, Cursor, Antigravity and OpenCode share the same records.

## Three kinds of record

| | Standing instruction | Commitment | Checkpoint |
|---|---|---|---|
| Example | "Keep track of failed approaches in this workspace." | "At handoff, tell the next agent which tests you didn't run." | goal, decisions + why, tried + why ruled out, verified, unverified, next |
| In force when | you confirm it, until revised or revoked | its event happens (and `not_before` has passed) | always informational, never authority |
| Who writes | you confirm; agents can only propose | you confirm; agents complete it explicitly | any bound session, under its own id |

Every record has a stable id, scope (all, main, delegated, one agent type, one
session), revision, provenance and timestamps. Revisions and revocations keep an
audit trail, and writes carry an expected revision to reject stale updates.

## How it works

```mermaid
flowchart LR
    U([You]) -- "rcp remember / revise / revoke" --> D
    subgraph Local machine
      D[(rcpd<br/>SQLite)]
      A1[rcp-claude hook] <-- JSON-RPC over Unix socket --> D
      A2[rcp-codex hook] <-- JSON-RPC over Unix socket --> D
      A3[rcp-cursor / rcp-antigravity / rcp-opencode hook] <-- JSON-RPC over Unix socket --> D
    end
    CC[Claude Code] -- "SessionStart / SubagentStart / prompt" --> A1
    A1 -- "&lt;rcp-memory&gt; context" --> CC
    CX[Codex CLI] -- same hooks --> A2
    A2 -- "&lt;rcp-memory&gt; context" --> CX
    CA[Cursor, Antigravity, OpenCode] -- their own hooks --> A3
    A3 -- "&lt;rcp-memory&gt; context" --> CA
    CC -. "rcp-claude checkpoint" .-> D
    CX -. "rcp-codex checkpoint" .-> D
```

1. **You** bind a folder to a project and confirm rules with the `rcp` CLI (the only
   path that can create authority).
2. **Hooks** (`SessionStart`, `UserPromptSubmit`, `SubagentStart`, …) ask `rcpd` for a
   packet and inject it as context. Ordinary turns get only deltas.
3. **Agents** save checkpoints and complete commitments by running bridge commands in
   their own shell. They can propose memory changes but never confirm them.

## Install

On macOS or Linux, Intel or ARM:

```bash
curl -fsSL https://github.com/getpier-dev/rcp/releases/latest/download/install.sh | sh
```

On Windows, in PowerShell (no administrator needed):

```powershell
irm https://github.com/getpier-dev/rcp/releases/latest/download/install.ps1 | iex
```

This downloads the build GitHub made for your computer, checks it against the release's
checksums, puts it in `~/.local/share/rcp/bin` and runs `rcp setup`. **Run the same command to
update.** To set up only some apps, name them: `… | sh -s -- claude codex service`. To read the
script first, open [scripts/install.sh](scripts/install.sh) or
[scripts/install.ps1](scripts/install.ps1), which also shows how to name apps on Windows.

You get `rcpd` (runtime), `rcp` (your CLI), `rcp-claude`, `rcp-codex`, `rcp-cursor`,
`rcp-antigravity`, `rcp-opencode` (adapters) and `rcp-probe` (reference client).

`rcp setup` links the binaries into `~/.local/bin` and keeps `rcpd` running at login (a LaunchAgent on
macOS, a systemd user service on Linux). It also adds the hooks for each app it finds
(`~/.claude/settings.json`, `~/.codex/hooks.json`, `~/.cursor/hooks.json`,
`~/.gemini/config/hooks.json`), keeping your own and saving a `.rcp-backup` copy first. OpenCode gets a
plugin instead, in a file of its own (`~/.config/opencode/plugins/rcp.js`). Codex still asks you
to trust new hooks (`/hooks`). `rcp setup remove` undoes all of it. Then bind each repo:
`rcp project bind .`

Running setup again keeps options you put in front of RCP's commands, like
`RCP_CLAUDE_NUDGE_TURNS=1` on a hook or `RCP_STATUSLINE_CMD` on the status line. A status line of
your own is never changed.

### Windows

Needs 64-bit Windows 10 (1803) or newer. These parts differ:

- Setup adds the programs' folder to your PATH instead of linking them, and `rcpw` keeps `rcpd`
  running, started at login from your own `Run` registry key. Its log is `~\.rcp\rcpd.log`.
- Hook commands work in Git Bash, PowerShell and cmd. They take no options in front; set
  `RCP_CLAUDE_NUDGE_TURNS` and the like as environment variables. A folder with a space in its
  name is written in its short form (`JANEDO~1`). On a drive without short names, install to a
  folder without spaces (`$env:RCP_INSTALL_DIR`).
- Open a new terminal after installing, so it finds `rcp`.
- Type the Pier key in PowerShell or Windows Terminal. Some Git Bash windows can't hide it.
- RCP inside WSL is a separate Linux install with its own memory.

### Build from source

Needs stable Rust.

```bash
git clone https://github.com/getpier-dev/rcp && cd rcp
cargo build --release --workspace --locked
./target/release/rcp setup        # or: rcp setup claude | codex | cursor | antigravity | opencode | service
```

The hooks point at this folder, so keep it. The installer above moves them to its own copy.

## Quick start (isolated, nothing installed)

```bash
export RCP_HOME=$(mktemp -d)/home
rcpd &                                   # foreground runtime; Ctrl-C or kill to stop
mkdir -p /tmp/rcp-try && rcp project bind /tmp/rcp-try
rcp remember --path /tmp/rcp-try "Keep track of failed approaches in this repo."
rcp commit   --path /tmp/rcp-try --on handoff "Tell the next agent which tests you didn't run."
rcp-claude settings > /tmp/rcp-settings.json      # prints hook config; installs nothing
cd /tmp/rcp-try && claude --settings /tmp/rcp-settings.json
```

Inside that session the first `<rcp-memory>` block shows the rule. Run `/compact`
and it comes back. Start a prompt with `handoff` and the commitment appears.
Outside the chat, manage memory with `rcp list`, `rcp show <id>`,
`rcp revise <id> "…"` and `rcp revoke <id>`. `rcp-probe recall --cwd /tmp/rcp-try`
reads the same state as a separate client.

## Supported clients

| Client | Verified on | Restore memory | Agent write-back | Subagents | Compaction | Usage limits |
|---|---|---|---|---|---|---|
| Claude Code | 2.1.337 | ✅ hooks | ✅ shell bridge | ✅ scoped, own identity | ✅ `SessionStart(compact)` | ✅ `StopFailure` + opt-in status line |
| Codex CLI | 0.167.0 | ✅ hooks | ✅ with the printed sandbox profile | ✅ scoped, own identity | ✅ auto-compaction | ✅ rollout `rate_limits` |
| OpenCode | 1.19.6 and 2.6.7 on macOS, with a scripted local model | ✅ plugin | ✅ shell bridge | ✅ scoped, own identity | ✅ with the next model call | ✅ failed turns only |
| Antigravity | 2.43.1 on macOS | ✅ hooks | ✅ shell bridge, outside the sandbox | ✅ scoped, own identity | ✅ before the next model call | ➖ not exposed |
| Cursor | 3.36.17 on macOS; compaction by tests only | ✅ hooks | ✅ shell bridge, outside the sandbox | ✅ scoped, own identity, in front of the task they are given | ✅ with the next tool result | ➖ not exposed |

Support is claimed only for the versions tested. On Windows, CI installs RCP and runs its hooks,
saving, restore and sync on a real machine, but no agent app has been run there yet. Each client's boundary is
documented below; please [open an issue](https://github.com/getpier-dev/rcp/issues/new/choose)
to request another client.

### Claude Code

`rcp-claude settings` prints a settings snippet (hooks, bridge permissions,
optional status line). It installs nothing; pass it with `--settings` or merge it
yourself.

#### Lifecycle mapping

| Claude Code hook | RCP action |
|---|---|
| `SessionStart` (`startup`/`resume`/`compact`/`clear`) | register the session (stable id per Claude `session_id`), recall for `session.*`, inject the packet as `additionalContext` |
| `UserPromptSubmit` | prompt starting with `handoff` → full recall for `handoff`; otherwise a delta recall that injects only if a rule was revised or revoked |
| `SubagentStart` | link the child under the parent (`agent_id`, `agent_type`), recall for `subagent.start`, inject into the child |
| `SubagentStop` | record the observed stop. A child with no checkpoint is asked once to record one; if it still has none, that becomes a gap for the parent |
| `Stop` | flush the opt-in sink; after N turns without a checkpoint (`RCP_CLAUDE_NUDGE_TURNS`, default 3, 0 = off), ask once to checkpoint, and again after N more |
| `PostToolUse` (only tools that edit files or run commands) | in a [long turn](#a-long-turn), ask for a checkpoint with the tool's result. Otherwise return without asking `rcpd` |
| `PreCompact`, `PostCompact` | record lifecycle evidence only |
| `SessionEnd`, `StopFailure` | record the evidence, then [recover](#work-that-was-never-saved) what the session changed and didn't save |
| runtime unreachable | the event is spooled to `$RCP_HOME/spool` and the model is told memory was not restored. On reconnect the spool is replayed as `adapter_unavailable` gaps |

Codex uses the same mapping through `rcp-codex`, recording evidence as
`codex.SessionStart`, `codex.PreCompact` and so on.

The model writes back with `rcp-claude` or `rcp-codex checkpoint|recall|propose|complete --session <its id>`.
These commands connect with the bridge role, so they cannot confirm or revoke
anything. They also refuse a session that belongs to a different project than the
current directory.

A separate session launched on purpose can carry a trusted reference instead of a
pasted recap: `rcp handoff-ref --session <id>` returns a single-use `rcpref_…`;
start the new session with `RCP_HANDOFF_REF=rcpref_… claude …`.

### Codex CLI

`rcp-codex settings` prints `hooks.json`, equivalent one-run `-c` flags and a
sandbox permission profile. It never trusts hooks for you.

**Boundaries (verified on codex-cli 0.167.0):**

* **Hooks:** `SessionStart` (`startup`/`resume`/`compact`), `UserPromptSubmit`,
  `SubagentStart`/`SubagentStop` (parent `session_id` + `agent_id`/`agent_type`),
  `PreCompact`/`PostCompact` (`trigger` `auto`/`manual`), `PostToolUse` (`apply_patch` and `Bash`),
  `Stop` and `SessionEnd` all fire.
  `additionalContext` reaches both the main thread and subagents. The hook
  `session_id` equals the `codex exec` thread id.
* **Hook trust:** Codex runs a non-managed hook only after you review and trust
  it (`/hooks`). A changed hook must be trusted again. `rcp-codex settings`
  prints the hooks; it never trusts them for you.
* **Sandbox:** by default Codex blocks Unix sockets, so the model's
  `rcp-codex checkpoint` fails with a message saying nothing was saved.
  Restoring memory still works, because hooks run outside the sandbox. To let
  the model write back, use the permission profile that `rcp-codex settings`
  prints. It is `:workspace` plus that one socket, with Codex's network proxy on
  and no allowed domains. Without the proxy, `network.enabled = true` would also
  open the internet (measured: `curl` returns 200 instead of a DNS failure). With
  the proxy, `curl` gets a 403 and the socket works. `sandbox_mode` or
  `--sandbox` override this profile. On Windows there is no such profile: the packet tells the
  model to run the command again outside the sandbox, which you approve.

### Cursor

`rcp setup cursor` adds the hooks to `~/.cursor/hooks.json`; `rcp-cursor settings` only prints them.
Recent versions of the Cursor app are called Grok Build. They read the same file.

| Cursor hook | RCP action |
|---|---|
| `sessionStart` | note that the chat is new. Cursor can lose what this hook returns, so nothing is injected here |
| `beforeSubmitPrompt` | register the chat (its `conversation_id`) and record the turn. The first prompt gets the packet as `additional_context`, later ones only a changed rule or a `handoff`. Before Cursor 3.36 these are queued |
| `postToolUse`, `postToolUseFailure` | note the file or command for [recovery](#work-that-was-never-saved), then inject what is queued, or ask for a checkpoint in a [long turn](#a-long-turn). With nothing to add it returns without asking `rcpd` |
| `preToolUse` (only `Task`, which starts a subagent) | link the subagent and put its packet in front of the task it is given (`updated_input`). It never answers whether the tool may run |
| `preCompact` | record it and queue a full packet |
| `stop` | flush the opt-in sink; ask once for a checkpoint after N turns (`RCP_CURSOR_NUDGE_TURNS`), and again after N more, or show the commitments of a handoff that used no tool, as `followup_message` |

**Boundaries:**

* **Late by one tool call.** After a compaction the model gets its packet with its next tool
  result, or with your next prompt if it used no tool. Before Cursor 3.36, everything waits for a tool result.
* **Subagents** get their packet once, when they start, as part of their task. No hook reaches them
  after a compaction of their own, and nothing says when one left in the background finishes.
* **Claude Code's hooks.** Cursor also runs the hooks in `~/.claude/settings.json`. `rcp-claude`
  recognises Cursor and leaves those chats to `rcp-cursor`, so set up both.
* **Terminal app.** Cursor's terminal app reads the same file but ignores what these hooks
  print, so nothing can be restored there.
* **Sandbox:** Cursor's command sandbox blocks the socket. The packet tells the model to run
  the command again outside it. Depending on your settings, Cursor asks you first; allowlist the
  path `rcp setup cursor` prints to stop being asked.

### Antigravity

`rcp setup antigravity` adds a hook group named `rcp` to `~/.gemini/config/hooks.json`, which the
app, its CLI and its IDE share; `rcp-antigravity settings` only prints it.

| Antigravity hook | RCP action |
|---|---|
| `PreInvocation` (before every model call) | first call: register the chat (its `conversationId`) and inject the packet with `injectSteps`. New prompt: record the turn, inject only changes, or everything on `handoff`. After a compaction: inject the full packet. In a [long turn](#a-long-turn): ask for a checkpoint. Otherwise return without asking `rcpd` |
| `PostToolUse` | note the file or command for [recovery](#work-that-was-never-saved); it adds nothing to the chat |
| `Stop` | flush the opt-in sink; ask once for a checkpoint after N turns (`RCP_ANTIGRAVITY_NUDGE_TURNS`), and again after N more, with `decision: continue`; record a turn that ended in an error |

**Boundaries:**

* **Prompts and compactions** have no hook of their own. RCP finds them in the conversation's
  `transcript.jsonl`, whose path the hook gets, as `USER_INPUT` and `CHECKPOINT` entries. It reads
  only what was added and keeps only the entries' types. That format isn't documented, so it may
  change; if the log can't be read, compactions go unnoticed.
* **Subagents** are linked to their top-level chat (`rootConversationId`), not to a subagent in between.
* **Sandbox:** Antigravity's command sandbox can't start RCP's programs, so the packet tells the
  model to save with `BypassSandbox: true`, which you approve. To stop being asked, add the path
  `rcp setup antigravity` prints under Settings > Permissions. On Windows Antigravity only matches
  whole commands, so it asks each time.

### OpenCode

`rcp setup opencode` writes a plugin to `~/.config/opencode/plugins/rcp.js`, which OpenCode 1
(1.18.29 or newer) and OpenCode 2 both load; `rcp-opencode settings` only prints it. The plugin holds
no logic about memory: it passes each event to `rcp-opencode` and hands the answer to OpenCode. Setup
never replaces a plugin of that name that isn't RCP's.

| When | OpenCode 1 | OpenCode 2 |
|---|---|---|
| A session or subagent starts, or is opened again | the packet is part of the system prompt of every call | the packet is added to the conversation before the next model call |
| You revise a rule, or say `handoff` | added to your message as a part of its own | added before the next model call |
| After a compaction | a fresh packet replaces the one in the system prompt | the full packet, before the next model call |
| A [turn takes long](#a-long-turn) | ask for a checkpoint, at the end of a tool's result | the same, before the next model call |
| A turn ends | ask once for a checkpoint after N turns (`RCP_OPENCODE_NUDGE_TURNS`), and again after N more | the same, and also of a subagent before it hands back |
| A turn dies on an error | recorded; 429 and 402 count as a usage limit | the same |
| You delete the session | its notes for recovery are deleted | the same |

**Boundaries:**

* **`opencode run` in OpenCode 1** exits as soon as the answer is there, so the reminder to save can't run.
* **Subagents in OpenCode 1** have already handed their answer back when RCP hears that they stopped, so
  they aren't asked to save.
* **Retries.** OpenCode 1 keeps trying after a rate limit instead of ending the turn, so RCP hears of
  it only when you stop it or it gives up.
* **Usage figures** aren't available to plugins, so there is no warning before a limit.
* **OpenCode 2** marks the hooks for a step and for a finished turn as experimental, so they may change.

The adapters keep one small file per chat under `$RCP_HOME/hooks/` with what is still to be shown and
when files were last changed. It holds no prompt text, no file names and no memory.

## A long turn

`Stop` asks for a checkpoint when a turn ends, but one turn can take hours. So when an edit tool
changed files and 30 minutes later nothing has been saved, the agent gets one line asking it to save and go on.
It comes with a tool result, so it doesn't interrupt the turn.

* **Rarely.** At most once per 30 minutes, and not within 30 minutes of `Stop` asking. The time counts from
  the first edit since the last save, so reading or running tests alone is never a reason.
* **Change it** with `RCP_CLAUDE_NUDGE_MINUTES`, or the same with `CODEX`, `CURSOR`, `ANTIGRAVITY` or
  `OPENCODE`. `0` turns it off.
* **Subagents** are never asked this way, and their edits don't count for the main agent.
* **Not seen:** files changed only by shell commands.

Claude Code and Codex need the new `PostToolUse` hook and OpenCode the new plugin: run `rcp setup` again
after updating. The installer does that for you. In Codex, then review and trust the new hook with
`/hooks`; until you do, Codex doesn't run it, and the hooks you already trust keep working.

## Sync with Pier (optional)

RCP works fully on one machine with no account. [Pier](https://getpier.dev/rcp)
is a hosted place to keep the same memory across machines, and to share it with agents
RCP has no adapter for (Copilot, Gemini CLI, ChatGPT, Grok: they reach Pier over MCP).

```sh
rcp pier login                       # paste a key from getpier.dev/app/keys (shared-context scopes)
rcp pier link github.com/you/repo --path .   # which Pier project this repo syncs to
rcp project sync on --path .                 # nothing leaves the machine until you do this
```

From then on the Stop hook delivers new checkpoints to Pier, and SessionStart pulls
Pier's latest state for the project, shown to the agent as **from Pier, not
confirmed by you**. The agent is told to read what changed in the code since the last
handoff's commit, in case you edited by hand. `rcp sync status` shows what's pending, the last error and the
last pull. `rcp pier logout` removes the key; queued checkpoints stay local.

## Usage limits

RCP cannot query or raise a vendor's limits. It reads what each CLI already
exposes and uses it for one purpose: get work checkpointed before a limit stops a
session, and record honestly when one did.

| | Codex CLI 0.167.0 | Claude Code 2.1.x |
|---|---|---|
| Usage figures | every hook gets `transcript_path`; the rollout's `token_count` events carry `rate_limits` (5h / weekly `used_percent`, `resets_at`, `rate_limit_reached_type`). Read from the file tail. | hooks get none. Only the status line gets `rate_limits` (Pro/Max/Ultra or a spend-limit gateway). Opt-in `rcp-claude statusline` caches them under `$RCP_HOME/usage/` and can pass through your own status line via `RCP_STATUSLINE_CMD`. |
| Limit hit | no failure hook. Detected at the next hook from `rate_limit_reached_type`, recorded once per limit window. | `StopFailure` hook (`error: rate_limit`, `billing_error`, `server_error`, ...), recorded when the turn dies. `Notification` `quota_auto_resume_*` are kept as evidence. |

What the adapter does:

* **Warn threshold.** At 85% or more of any window (`RCP_<CLI>_LIMIT_WARN`, `0`
  disables), each prompt carries an `<rcp-usage>` line telling the model to
  checkpoint now, before any other work. Stop blocks once if any turn is
  unsaved (never loops: `stop_hook_active`).
* **Sync first.** With Pier sync on, `checkpoint` delivers to Pier before it
  returns, so the last command a session runs near a limit is already synced.
  A prompt over the threshold, and a turn a limit stops, also send anything
  still queued.
* **When a limit stops a turn.** A `limit.hit` gap (or `turn_failed` for other
  API errors) is recorded with the error, the usage figures and the number of
  turns since the last checkpoint. The resumed session sees it under Known
  gaps. So does any later session that inherits that session's checkpoint, in
  Claude Code or Codex. RCP never claims the lost work was saved.

## Work that was never saved

A limit, a crash or a closed window can stop an agent before it checkpoints. Claude Code and
Codex keep a log of each session on your computer, and RCP reads the end of it. For Cursor,
Antigravity and OpenCode, RCP notes each finished tool call itself, in `$RCP_HOME/journal/`. From
either, it leaves the next agent the facts:

* the project files its edit tools changed,
* the last commands it ran, and which failed. One whose result nobody saw says so: run in the
  background, never allowed to run, or in a line like `npm test | tail` that works either way,
* what it was in the middle of, when the log shows no result for it (Claude Code and Codex only).

They become a checkpoint marked `recovered`. The next session in the project gets it under
"Work that was never saved", beside the last real checkpoint and never in place of it, until an
agent saves again. It says that it was found automatically and isn't verified.

**What it leaves out.** Your messages, the agent's replies, command output, code and the log's
path are never copied. Of a command only the tool and its subcommand are kept (`npm run build`,
`git push`), and only for well-known tools, because arguments can hold keys. RCP's own notes hold no
more than that either: file names, those command names, whether they worked, and when. They are
readable only by you, and those left alone for 14 days are deleted when a new chat makes its first. With Pier sync on,
Pier gets the same facts and nothing more. File names are part of them.

**What it can't know.** Why something was done, whether it works, and files changed by shell
commands or subagents. A session that ended normally having edited nothing with its edit tools
isn't recovered. Only the last 24 MB of a log is read; when that doesn't reach back to the last
save, the checkpoint says so.

**When it runs.** When a turn dies on an error (not in Codex, which has no hook for it), when the app
says that a session ended, and when any session starts in the project: that one looks at sessions of the last seven days whose log has been quiet for ten minutes,
or, for Codex, ended on a limit.

Turn it off with `RCP_CLAUDE_RECOVER=0`, or the same with `CODEX`, `CURSOR`, `ANTIGRAVITY` or
`OPENCODE`. Then nothing is noted, and the path of that session's log isn't recorded either, so no
other session can read it.

## Security model

- Only processes running as your uid can connect (socket `0600`, `0700` directory,
  peer-uid check). On Windows the access list of `$RCP_HOME`, which the socket inherits, lets in
  only you, SYSTEM and administrators.
- The user role needs `$RCP_HOME/user.token`. Adapters never read it, so hooks and
  bridge commands can only propose.
- **Any process with your uid can read that token**, including an agent's shell
  tool. To stop an agent from self-confirming, deny it, for example with Claude Code
  permissions `Read(~/.rcp/user.token)` and `Bash(rcp *)`. On one machine and one
  uid the protocol separates authority but cannot enforce it against a hostile local
  process.
- With sync off (the default) nothing is queued or delivered anywhere.
- A Pier key reaches RCP only through `rcp pier login`, which you run. It is stored in
  `$RCP_HOME/pier.json` (`0600`) and is never shown to agents, printed or logged. Use a
  key with only the two shared-context scopes, locked to one project.

See [SECURITY.md](SECURITY.md) to report a vulnerability.

## Performance

Release build, Apple Silicon, measured by `scripts/bench.sh 200` (including process
spawn of the hook binary):

| path | time |
|---|---|
| `SessionStart(compact)` hook with 20 rules (6 KB packet) | ~2.9 ms |
| `UserPromptSubmit` hook, nothing changed | ~2.6 ms |
| `rcp-claude checkpoint` (fsync'd SQLite commit) | ~3.3 ms |
| hook in an unbound folder | ~2.6 ms |

No async runtime and no background work. One thread per connection, prepared
statement cache, WAL with `synchronous=FULL`. Binaries are 0.4–2.7 MB.

## Development

```bash
cargo test --workspace          # end-to-end tests against the real binaries, fake clock, no network
scripts/bench.sh 200            # hook-path latency
demo/claude/run.sh              # live Claude Code demo (isolated temp dirs; uses your Claude login)
demo/codex/run.sh               # live Codex demo, incl. a Claude → Codex hand-over
```

The live demos use temporary `RCP_HOME`s and workspaces, pass hooks per run
(`--settings`, `-c`) and keep your global agent config out
(`--setting-sources project,local`, `--strict-mcp-config`, `--ignore-user-config`).
They make real model calls and print PASS/FAIL per check with paths to the evidence.

<details>
<summary>Repository layout</summary>

```
crates/rcp/            runtime library + binaries
  src/store.rs           SQLite implementation of every method (private layout)
  src/server.rs          socket server, roles, peer-uid check
  src/adapter/           shared lifecycle adapter (hooks, bridge, usage limits, recovery)
  src/sys/               what differs between Unix and Windows
  src/bin/rcpd.rs        the runtime (foreground)
  src/bin/rcpw.rs        keeps rcpd running on Windows
  src/bin/rcp.rs         your CLI (user role)
  src/bin/rcp-claude/    Claude Code profile
  src/bin/rcp-codex.rs   Codex CLI profile
  src/bin/rcp-cursor.rs, rcp-antigravity.rs, rcp-opencode.rs
  tests/                 end-to-end tests
crates/rcp-probe/      independent minimal client written only from SPEC.md
demo/                  live demos against the real CLIs
scripts/bench.sh       latency of the hook paths
scripts/test-windows.ps1  installs and uses a package on a Windows CI machine
```

</details>

## Status

RCP is an early **v0** (protocol 0.1). The wire contract may still change before
1.0; breaking changes will bump the protocol version. Pier sync delivers
checkpoints to Pier and pulls shared state back, per project, when you turn it on. Contributions are welcome. Start with [CONTRIBUTING.md](CONTRIBUTING.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

## Recurring reminders

With the daemon running, run these commands from a bound project. The clock uses UTC.

```sh
rcp clock now
rcp clock every 300 "Check build progress and report changes"
rcp clock list
rcp clock watch
```

The first reminder is due in five minutes. An active agent host can read one JSON
batch per line from `watch` and pass it to its agent. Without a watcher, the next
session start or prompt picks up due reminders. These consumers compete for the
same ticks. Use `rcp clock list` to inspect without consuming. Stop watching with
Ctrl-C and remove a schedule with `rcp clock cancel <id>`.

Schedules persist locally across restarts. Missed intervals produce one reminder
per task. RCP never executes the text or wakes a closed model. A host must be
running to act between prompts. Treat reminders as project data and keep normal
approval checks in place.
