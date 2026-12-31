# RCP: Remember Context Protocol, version 0.1

RCP keeps what a user deliberately asked AI agents to remember, with its scope and
provenance, outside any one conversation, and gives it back at the lifecycle
boundary where it matters. This document is the wire contract. It says nothing
about storage: the reference runtime uses SQLite, another implementation may use
anything that keeps these semantics.

The question every method answers: what did the user ask the agent to remember,
when should it come back, and can we prove it survived without the old chat?

## 1. Records

| Record | What it is | Who can create it | Lifecycle |
|---|---|---|---|
| **Instruction** | A standing rule in the user's own words, e.g. "Use Pier to save progress on this repo." | Proposed by anyone; **in force only after the user confirms** | `active` → new revision (`superseded`) → `revoked` (terminal) |
| **Commitment** | Something to bring back when a lifecycle event happens, optionally not before a time. | Same as instruction | `active`/`revoked`, plus `status`: `open` → `completed` \| `cancelled`. Being shown is recorded as a *presentation*, never as completion. |
| **Checkpoint** | What is known about the work: goal, decisions (+why), tried/ruled out (+why), verified, unverified, next. | Any session bound to the project | Append-only. Cannot create instructions or authority. |

Every record has a stable ID, a project, a revision, provenance (actor + session)
and timestamps. Memories keep every revision (audit trail). A memory is changed only
by naming the revision you are changing (`base_revision`); a stale writer gets
`conflict` and nothing is written. A revoked memory can never be revised, confirmed
or restored.

**Unknown stays unknown.** In a checkpoint, an absent field or `null` means "not
reported"; `[]` means "reported: none". A decision without `why` or a tried route
without `why_ruled_out` is stored as `null` and surfaced as a `missing_reason` gap.
Every checkpoint entry carries `source`: `agent_reported`, `runtime_observed` or
`user_stated` (a bridge may not use `user_stated`).

### Scope

```json
{"audience": "all"}                                   // every session in the project
{"audience": "main"}                                  // top-level sessions only
{"audience": "delegated", "agent_type": "reviewer"}   // delegated children (optionally of one type)
{"audience": "session", "session_id": "ses_…"}        // exactly one session (private)
```

### Projects and sessions

A **project** exists only through explicit user bindings of absolute directories.
A session's project is the longest bound directory containing its `cwd`. Two
folders with the same name are different projects unless the user binds both to
the same project. A session with no binding is **unbound**: recall returns nothing
but an `unbound_session` gap.

A **session** has a stable RCP id for its `(client, external_id)` pair, so the same
Claude session keeps its identity across compaction and resume. A **child** session
is linked to a parent only when the adapter can establish lineage
(`sessions/linkChild`, or a single-use `handoff_ref`). A child inherits the parent's
project, gets its own ID, and sees: rules whose scope applies to it, its own
checkpoints, then its nearest ancestor's latest checkpoint. It never sees a
sibling's checkpoints or `session`-scoped rules. Only top-level sessions fall back
to the project's latest top-level checkpoint.

### Lifecycle events

`session.start`, `session.resume`, `session.compact`, `session.clear`,
`subagent.start`, `turn`, `handoff`, `session.end`.
A commitment names exactly one. `not_before` makes it *eligible* at the next recall
for that event at or after that time; RCP never wakes a machine or launches a model.

## 2. Transport

* Unix domain socket, mode 0600 inside a 0700 directory. Default
  `$RCP_SOCKET`, else `$RCP_HOME/rcp.sock`, else `~/.rcp/rcp.sock`.
* The runtime accepts only peers with its own uid.
* On Windows it is a Unix domain socket too (`AF_UNIX`), directly in `$RCP_HOME`; `~` is the
  user's profile folder. The folder's access list, inherited by the socket, admits only the
  user, SYSTEM and administrators.
* Framing: one JSON-RPC 2.0 object per line (UTF-8, `\n`). No batches.
  Notifications (no `id`) get no reply.
* A successful reply to a write means the record is durable locally.

### Roles

Each connection is a **bridge** (default; model-facing adapters and tools) or the
**user**. `rcp/hello` with `role: "user"` must present the token stored in
`$RCP_HOME/user.token` (0600). Only the user may `projects/bind`,
`projects/setSync`, `memory/confirm`, `memory/reject`, `memory/revoke`, cancel a
commitment, or write `user_stated` entries. A bridge may read, propose, register
sessions, append checkpoints, record events and complete commitments (naming the
completing session).

## 3. Methods

Errors use JSON-RPC codes; `error.data.kind` names the RCP error:

| code | kind | meaning |
|---|---|---|
| -32602 | invalid_params | bad or missing parameter |
| -32001 | not_found | unknown id |
| -32002 | conflict | stale `base_revision`/`revision`; `data.current_revision` is the live one |
| -32003 | forbidden | role not allowed |
| -32004 | revoked | the memory is revoked; terminal |
| -32005 | unbound | session has no project |
| -32006 | idempotency_mismatch | `event_id` reused with different content |
| -32007 | lineage_unknown | cannot link a child to that parent |
| -32010 | unsupported_version | `data.supported_versions` lists what works |

### rcp/hello, rcp/discover

```json
→ {"jsonrpc":"2.0","id":1,"method":"rcp/hello","params":{"version":"0.1","client":{"name":"my-client","version":"1.0"}}}
← {"jsonrpc":"2.0","id":1,"result":{"version":"0.1","role":"bridge"}}

→ {"jsonrpc":"2.0","id":2,"method":"rcp/discover"}
← {"jsonrpc":"2.0","id":2,"result":{"protocol":"rcp","version":"0.1","supported_versions":["0.1"],
    "runtime":{"name":"rcpd","version":"0.5.0"},
    "capabilities":{"events":["session.start","session.resume","session.compact","session.clear","subagent.start","turn","handoff","session.end"],
      "memory_kinds":["instruction","commitment"],"audiences":["all","main","delegated","session"],
      "time_gate":true,"delta_recall":true,"handoff_refs":true,"roles":["bridge","user"],
      "sinks":{"pier":"absent"},"fake_clock":false}}}
```

### projects/bind (user), projects/resolve, projects/list, projects/setSync (user)

```json
→ {"method":"projects/bind","params":{"path":"/Users/me/src/app","name":"app"}}
← {"result":{"path":"/Users/me/src/app","project":{"id":"prj_9f…","name":"app","bindings":["/Users/me/src/app"],"sync":{"pier":false},"created_at":"…"}}}
→ {"method":"projects/resolve","params":{"path":"/Users/me/src/app/lib"}}
← {"result":{"binding":"/Users/me/src/app","project":{"id":"prj_9f…", "…":"…"}}}
→ {"method":"projects/setSync","params":{"project_id":"prj_9f…","sink":"pier","enabled":true}}
```

Paths are absolute, as the runtime does not share a client's working folder. `projects/bind`
refuses a relative one and `projects/resolve` finds no project for it.

### sessions/register, sessions/linkChild, sessions/get, sessions/lookup, sessions/unsaved, handoffs/create

```json
→ {"method":"sessions/register","params":{"client":"claude-code","external_id":"<claude session_id>","cwd":"/Users/me/src/app"}}
← {"result":{"existing":false,"notes":[],"session":{"id":"ses_1a…","client":"claude-code","external_id":"…",
     "project_id":"prj_9f…","parent_id":null,"agent_type":null,"lineage_source":null,"bound":true,"created_at":"…"}}}

→ {"method":"sessions/linkChild","params":{"parent_session_id":"ses_1a…","client":"claude-code",
     "external_id":"<agent_id>","agent_type":"reviewer","lineage_source":"claude-code:SubagentStart"}}
← {"result":{"existing":false,"session":{"id":"ses_7c…","parent_id":"ses_1a…","agent_type":"reviewer","bound":true,"…":"…"}}}

→ {"method":"handoffs/create","params":{"session_id":"ses_1a…"}}
← {"result":{"handoff_ref":"rcpref_…","project_id":"prj_9f…","expires_at":"…","single_use":true}}
```

`sessions/register` with `handoff_ref` links the new session as a child of the
referring session (single use, expires). An invalid reference registers the
session without lineage and adds a `handoff_ref_rejected` note.

`sessions/unsaved` (when discovery advertises `recovery: true`) tells an adapter whose work to look
for in an app's own log. With `session_id` it answers for that session. With `project_id` it lists up
to 40 top-level sessions, except `except`, that had a `turn` naming a log in the last seven days:

```json
→ {"method":"sessions/unsaved","params":{"project_id":"prj_9f…","except":"ses_1a…"}}
← {"result":{"sessions":[{"session_id":"ses_7c…","client":"codex","log":"/Users/me/.codex/sessions/…","roots":["/Users/me/src/app"],
     "created_at":"2026-12-19T09:00:00Z","saved_at":"2026-12-19T10:00:00Z","saved_checks":true,
     "recovered_through":null,"looked_bytes":null}]}}
```

`looked_bytes` is the log's size when an adapter last read it (`recover.looked`): one that hasn't
grown has nothing new. Work from before `created_at` isn't the session's own, because a session
branched off another starts with a copy of its log.

`log` is the last `detail.log` a `turn` event carried. It is local evidence and never goes to a sink.

### memory/propose, memory/confirm (user), memory/reject (user), memory/revoke (user)

```json
→ {"method":"memory/propose","params":{"project_id":"prj_9f…","kind":"instruction",
     "text":"Use Pier to save progress and decisions on this repo.","scope":{"audience":"all"},
     "proposed_by":{"session_id":"ses_1a…"}}}
← {"result":{"effective":false,"note":"a draft has no effect until the user confirms it with memory/confirm",
     "draft":{"draft_id":"drf_44…","state":"pending","proposed_by":{"actor":"agent","session_id":"ses_1a…"},"…":"…"}}}

→ {"method":"memory/confirm","params":{"draft_id":"drf_44…"}}            // user role
← {"result":{"duplicate":false,"memory":{"id":"mem_0b…","kind":"instruction","revision":1,"state":"active","owner":"user","…":"…"}}}

// Change: propose a revision against the revision you saw.
→ {"method":"memory/propose","params":{"text":"Use Pier only for decisions.","supersedes":{"memory_id":"mem_0b…","base_revision":1}}}
// Commitment:
→ {"method":"memory/propose","params":{"project_id":"prj_9f…","kind":"commitment",
     "text":"At handoff, tell the next agent which tests you didn't run.",
     "trigger":{"event":"handoff","not_before":"2026-12-20T09:00:00Z"}}}

→ {"method":"memory/revoke","params":{"memory_id":"mem_0b…","base_revision":2,"reason":"done with Pier here"}}
← {"result":{"duplicate":false,"memory":{"id":"mem_0b…","revision":3,"state":"revoked","…":"…"}}}
// Stale client:
→ {"method":"memory/revoke","params":{"memory_id":"mem_0b…","base_revision":1}}
← {"error":{"code":-32004,"message":"memory mem_0b… is revoked; …","data":{"kind":"revoked","current_revision":3}}}
```

Confirming a draft whose `base_revision` is no longer current returns `conflict`.
So does revising a commitment that is already completed or cancelled.
Revoking rejects pending drafts that would revise the memory. Re-sending an exact
confirm or revoke returns `duplicate: true`.

`memory/get` returns the memory with all `revisions`, its `presentations` and its
`resolution`. `memory/list` lists a project's memories (`include_inactive`).
`memory/proposals` lists pending drafts.

### context/recall

Given a session and the event happening now, return what applies. Reading never
completes anything. With `record_presentation: true` the runtime records which
commitments were shown (evidence) and remembers what this session was given.

```json
→ {"method":"context/recall","params":{"session_id":"ses_1a…","event":"session.compact",
     "budget_chars":6000,"record_presentation":true,"mode":"full"}}
← {"result":{"unchanged":false,"packet":{
     "session":{"id":"ses_1a…","bound":true,"…":"…"},"event":"session.compact","bound":true,"project_id":"prj_9f…",
     "instructions":[{"id":"mem_0b…","revision":2,"text":"…","scope":{"audience":"all"},"owner":"user","confirmed_at":"…"}],
     "commitments":[],
     "checkpoint":{"id":"ckpt_…","session_id":"ses_1a…","revision":3,"origin":"own","goal":"…",
       "decisions":[{"text":"keep SQLite","why":"single file","source":"agent_reported"}],
       "tried":[{"text":"sled","why_ruled_out":null,"source":"agent_reported"}],
       "verified":null,"unverified":[{"text":"live Pier delivery","source":"agent_reported"}],"next":null,
       "durability":"saved_locally","sync":{"pier":"not_queued"},"created_at":"…"},
     "references":[],"withdrawn":[],"deferred_commitments":1,"pending_proposals":0,
     "gaps":[{"kind":"missing_reason","checkpoint_id":"ckpt_…","entry":"tried[0]","detail":"nobody recorded why this was ruled out"}],
     "complete":true,"generated_at":"…"}}}
```

Order and budget: applicable instructions first, then the chosen checkpoint, then
recovered work, then eligible commitments. Anything that does not fit is listed in `references` by id
and `complete` is `false`. Nothing is dropped silently.

`mode: "delta"` answers `{"unchanged": true, "packet": null}` when the set of
applicable instruction/commitment revisions equals what this session was last
given; otherwise a full packet whose `withdrawn` lists what was `revoked`,
`revised` or `no_longer_applicable` since then. Adapters use it on ordinary turns
so a correction reaches an already running session on its next turn.

Gaps come from three places: derived (`no_checkpoint`, `missing_reason`), the
session being unbound, and recorded gap events for this session, its ancestors
or the project (for example `adapter_unavailable`,
`child_finished_without_checkpoint`).

### checkpoints/append, checkpoints/get, checkpoints/list

```json
→ {"method":"checkpoints/append","params":{"event_id":"ckpt_2f9a","session_id":"ses_7c…",
     "goal":"Port parser","decisions":[{"text":"keep the old AST","why":"downstream tools depend on it"}],
     "tried":[{"text":"tree-sitter","why_ruled_out":"no grammar for the DSL"}],
     "verified":[{"text":"unit tests pass"}],"unverified":[{"text":"perf on large files"}],"next":[{"text":"wire CLI"}]}}
← {"result":{"duplicate":false,"checkpoint":{"id":"ckpt_2f9a","session_id":"ses_7c…","revision":1,
     "durability":"saved_locally","sync":{"pier":"not_queued"},"…":"…"}}}
```

`event_id` is the idempotency key and the checkpoint ID. The same `event_id` with
the same content returns `duplicate: true` (safe after a lost acknowledgment);
with different content it fails with `idempotency_mismatch`. `revision` is assigned
per session. The session must be bound. `sync.pier` is `"not_queued"` (sync off),
or `{"status":"pending"|"confirmed","receipt":…}`. Saved locally, pending and
confirmed by the sink are reported separately.

A checkpoint with `recovered` was written by an adapter, not an agent: it holds what the app's log
showed after the session's last save. `through` is the time of the last log entry it covers, `files`
the project files edit tools changed (at most 100), `reason` is `stop-failure`, `session-end` or `work`.
Its entries are `runtime_observed`.

```json
"recovered": {"through":"2026-12-19T11:20:00Z","files":["src/cli.rs"],"reason":"stop-failure"}
```

An adapter MUST NOT copy messages, command output, command arguments or file contents into it. The
runtime records `checkpoint.recovered` instead of `checkpoint.appended`, so `turns_since_checkpoint`
keeps counting. A recovered checkpoint is never chosen as a packet's `checkpoint`; a top-level session
gets those saved after it in `packet.recovered`, one per session and at most three. A sink that keeps one state
per session gets it on top of the session's last saved checkpoint.

### commitments/resolve

```json
→ {"method":"commitments/resolve","params":{"memory_id":"mem_c1…","revision":1,"resolution":"completed",
     "session_id":"ses_1a…","note":"listed the e2e tests I skipped"}}
← {"result":{"duplicate":false,"memory":{"status":"completed","…":"…"},
     "resolution":{"revision":1,"resolution":"completed","actor":"agent","session_id":"ses_1a…","note":"…","created_at":"…"}}}
```

Completion is explicit. A hook firing, a presentation, a summary or a sync is not
completion. `cancelled` requires the user role.

### events/record, events/list

Lifecycle evidence the adapter observed, kept apart from what agents reported.

```json
→ {"method":"events/record","params":{"session_id":"ses_1a…","client":"claude-code","kind":"claude.PreCompact","detail":{"trigger":"manual"}}}
→ {"method":"events/record","params":{"project_id":"prj_9f…","client":"claude-code","kind":"adapter_unavailable","gap":true,
     "occurred_at":"2026-12-19T10:00:00Z","detail":"runtime unreachable during SessionStart"}}
```

The runtime itself records `packet.presented` (event and memory fingerprint) for
every recall with `record_presentation`, and `checkpoint.appended` for every new
checkpoint. Events of kind `turn` are counted: `sessions/get` returns
`checkpoint_count`, `turns_since_checkpoint` and `turns_since_nudge` (since the last
`nudge.checkpoint` event), so an adapter can ask an agent to
checkpoint at a natural boundary rather than relying on the user to prompt for
it. `events/list` (`project_id` or `session_id`) returns the evidence in order.
The default page contains up to 500 events. Set `limit` from 1 to 5000.
When a response includes `next_after_id`, pass that value as `after_id`
with the same filters to continue after the last returned event.

### sync/status, sync/flush, sync/pull

Sinks are optional and opt-in per project (`projects/setSync`, user role). A
checkpoint is queued only if its project had sync enabled when it was appended.
`sync/flush` delivers pending items, keyed by checkpoint ID so retries are
idempotent. An optional `checkpoint_id` restricts delivery to one pending item
and still respects the project filter and sync policy. Omitting it keeps the
normal batch behavior. With no sink configured it returns `{"sink":"absent"}` and items stay
pending. The runtime never flushes on its own.

```json
→ {"method":"sync/flush","params":{"project_id":"prj_9f…"}}
← {"result":{"sink":"pier","delivered":1,"already_had":0,"failed":0}}
→ {"method":"sync/status","params":{"project_id":"prj_9f…"}}
← {"result":{"enabled":true,"sink":"pier","pending":0,"confirmed":4,"last_error":null,"pulled_at":"2026-12-19T11:37:58Z"}}
```

A failed delivery stays `pending` with `last_error` and is eligible for retry on the next flush.
The reference runtime takes up to 50 rows per flush, preferring fewer attempts and then older
updates. Overlapping flushes skip rows already being delivered. A confirmed receipt is final.
`already_had` covers a retry after a lost acknowledgment, and a sink that already
holds a newer checkpoint from the same session (which supersedes the retried one).

`sync/pull` (`project_id`) fetches the project's shared state from the sink into a
local snapshot. It does nothing unless sync is on for the project. `context/recall`
then carries it as `packet.pier`:

```json
"pier": {"from":"pier","authority":"shared_state_not_user_confirmed","fetched_at":"…","text":"…","truncated":false}
```

`pier` is `null` when sync is off or nothing was pulled. It is never an instruction
or a confirmed memory; clients MUST present it as data from other agents (the
reference renderer quotes it line by line). It counts against `budget_chars` after
instructions, the checkpoint and commitments.

#### The Pier sink (informative)

The reference runtime's real sink delivers to Pier (`https://getpier.dev`, or another
URL) over HTTPS:

* Credentials live in `$RCP_HOME/pier.json` (mode `0600`), written only by the user's
  CLI (`rcp pier login`). Adapters never read or receive the key. RCP's core path
  needs no Pier account.
* `rcp pier link <pier-project>` maps an RCP project to a Pier project (a name or git
  remote); unlinked projects use the RCP project name.
* A checkpoint is sent as `POST /api/v1/context/{project}/checkpoint` with
  `session = "rcp-<session id>"`, `seq = revision` and a content `hash` of the
  checkpoint ID and payload. `decisions` and `tried` go both as text (with
  "(no reason recorded)" where the reason is unknown) and structured under
  `data.rcp`, where an unknown reason stays `null`. Pier replies `saved`, `unchanged`
  or `stale`, each with a `receipt`; the last two map to `already_had`.
* Pier keeps the newest checkpoint per session, so a later checkpoint replaces an
  earlier one in Pier's view. RCP's local record keeps every checkpoint.
* `sync/pull` reads `GET /api/v1/context/{project}?format=md`.

## 4. Conformance notes for clients

* Always fetch fresh at each boundary; never cache a packet across boundaries.
* Treat `complete: false` as "more is in force than shown".
* Inject nothing for an unbound session, and never guess lineage.
* A client that cannot reach the runtime must say so to the model rather than act
  as if there were no memories.

### Adapter-recorded event kinds (informative)

Adapters record lifecycle evidence with `events/record`. Kinds this implementation uses:
`<cli>.SessionStart|PreCompact|PostCompact|SessionEnd|Notification`, `turn`, `nudge.checkpoint`,
`usage.warning` (detail `usage`), `recover.looked` (a log was read: detail `bytes`, `found`), and two gap kinds:

* `limit.hit`: a usage limit stopped, or may have stopped, a turn. Detail: `summary`, `error`, `usage`
  (`windows[] {name, used_percent, resets_at}`, `reached`), `turns_since_checkpoint`, and `observed_by`
  (`StopFailure` or `rollout`).
* `turn_failed`: a turn ended on another API error. Same detail shape.

`context/recall` returns gap events recorded by the session and its ancestors. It also returns gap
events recorded by the session whose checkpoint the packet inherits, at or after that checkpoint's
`created_at`, so a successor learns that its predecessor was cut off. Renderers SHOULD show `detail.summary`
when it is present.

### Optional clock capability

When discovery advertises `clock: true`, both roles can use the following methods.
Times are RFC 3339 UTC. Schedules are local to a project and do not sync.

- `clock/now` takes no parameters and returns `now` and `epoch_ms`.
- `clock/every` takes `project_id`, integer `every_seconds` (1–31536000) and
  `task` (1–512 trimmed UTF-8 bytes). Returns a new `id` and `next_at`, one
  period from creation. Each call creates a distinct schedule.
- `clock/list` takes `project_id` and returns `now`, `tasks` (each with `id`,
  `task`, `every_seconds`, `due_at`) and `wait_ms` until the earliest due time
  (null for no schedules).
- `clock/take` has the same shape but atomically claims up to eight due tasks
  in due-time and ID order. Each advances to the first future tick on its
  original cadence. `wait_ms` reflects the remaining queue. Delivery is
  at most once per tick, so a lost reply can lose a reminder.
- `clock/cancel` takes `project_id` and `id` and returns boolean `cancelled`.
