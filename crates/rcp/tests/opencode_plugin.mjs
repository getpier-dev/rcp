// Drives RCP's OpenCode plugin the way OpenCode 1 and 2 do. Run by tests/opencode.rs.
import assert from "node:assert/strict"
import { pathToFileURL } from "node:url"

const [file, cwd] = process.argv.slice(2)
const { default: plugin } = await import(pathToFileURL(file))
assert.equal(plugin.id, "rcp")

// ------------------------------------------------------------ OpenCode 1
{
  const sent = []
  const parents = { ses_child: "ses_one" }
  const client = {
    session: {
      get: async ({ path }) => ({ data: { parentID: parents[path.id], directory: cwd } }),
      promptAsync: async (m) => sent.push(m),
    },
  }
  assert.equal(await plugin.setup({ options: {} }), undefined, "OpenCode 1 calls this too")
  const h = await plugin.server({ client, directory: cwd })
  const say = async (id, text) => {
    const output = { message: { id: "msg_1", agent: "build", model: { providerID: "p", modelID: "m" } }, parts: [{ type: "text", text }] }
    await h["chat.message"]({ sessionID: id }, output)
    return output.parts
  }
  const call = async (id, first = "You are opencode") => {
    const o = { system: [first] }
    await h["experimental.chat.system.transform"]({ sessionID: id }, o)
    return o.system.slice(1).join("\n")
  }
  const event = (type, properties) => h.event({ event: { type, properties } })

  assert.equal((await say("ses_one", "go")).length, 1, "the packet isn't added to what the user wrote")
  assert.match(await call("ses_one"), /RULE-ONE/)
  assert.match(await call("ses_one"), /RULE-ONE/, "on every call")
  assert.equal(await call("ses_one", "You are a title generator. You output"), "")
  assert.equal(await call("ses_other"), "", "a session it never saw")

  await say("ses_child", "look")
  assert.match(await call("ses_child"), /event="subagent.start"/)
  await event("session.idle", { sessionID: "ses_child" })
  assert.equal(sent.length, 0, "a subagent that answered can't go on")

  await h["experimental.session.compacting"]({ sessionID: "ses_one" }, { context: [] })
  assert.equal(await call("ses_one"), "", "the call that writes the summary")
  assert.match(await call("ses_one"), /event="session.compact"/)

  const after = (tool, args, metadata) => h["tool.execute.after"]({ tool, sessionID: "ses_one", callID: "c", args }, { title: "", output: "SECRET", metadata })
  await after("write", { filePath: "a.rs", content: "SECRET" }, {})
  await after("apply_patch", { patchText: "*** Begin Patch\n*** Update File: b.rs\n+SECRET\n*** End Patch" }, {})
  await after("bash", { command: "npm test -- --token SECRET" }, { exit: 1 })
  await after("read", undefined, undefined)

  // Work that went unsaved for long: the request to save is read with the tool's result.
  await say("ses_long", "go")
  const write = async () => {
    const o = { title: "", output: "Wrote file", metadata: {} }
    await h["tool.execute.after"]({ tool: "write", sessionID: "ses_long", callID: "c", args: { filePath: "a.rs" } }, o)
    return o.output
  }
  assert.equal(await write(), "Wrote file")
  process.env.RCP_OPENCODE_NUDGE_MINUTES = "0.00001"
  assert.match(await write(), /^Wrote file\n\nRCP: .*checkpoint --session/)
  delete process.env.RCP_OPENCODE_NUDGE_MINUTES
  assert.equal(await write(), "Wrote file", "once")

  await say("ses_one", "2")
  await event("session.error", { sessionID: "ses_one", error: { name: "APIError", data: { statusCode: 429 } } })
  await event("session.idle", { sessionID: "ses_one" })
  await event("session.idle", { sessionID: "ses_one" })
  await say("ses_one", "3")
  await event("session.error", { sessionID: "ses_one", error: { name: "MessageAbortedError", data: {} } })
  await event("session.idle", { sessionID: "ses_one" })
  assert.equal(sent.length, 0, "not after an error, nor when the user stopped it")
  await say("ses_one", "4")
  await event("session.idle", { sessionID: "ses_one" })
  await event("session.idle", { sessionID: "ses_one" })
  assert.equal(sent.length, 1, "asked once")
  assert.equal(sent[0].path.id, "ses_one")
  assert.equal(sent[0].body.agent, "build")
  const ask = sent[0].body.parts[0]
  assert.match(ask.text, /checkpoint --session/)
  assert.equal((await say("ses_one", ask.text)).length, 1, "its own message isn't a prompt")
  const parts = await say("ses_one", "handoff")
  assert.equal(parts.length, 2)
  assert.ok(parts[1].synthetic && parts[1].id.startsWith("prt_") && parts[1].messageID === "msg_1")
}

// ------------------------------------------------------------ OpenCode 2
{
  const hooks = {}
  const said = []
  const feed = []
  let wake
  const ctx = {
    location: { directory: cwd },
    session: {
      hook: async (n, f) => (hooks[n] = f),
      get: async ({ sessionID }) => ({ parentID: sessionID === "ses_sub" ? "ses_two" : undefined, location: { directory: cwd } }),
      synthetic: async (m) => said.push(m),
    },
    tool: { hook: async (n, f) => (hooks[n] = f) },
    event: {
      subscribe: async function* ({ signal }) {
        while (!signal.aborted) {
          if (feed.length) yield feed.shift()
          else await new Promise((r) => (wake = r))
        }
      },
    },
  }
  const stop = await plugin.setup(ctx)
  const step = async (id) => {
    const messages = []
    await hooks["experimental.step"]({ sessionID: id, first: true, messages })
    return messages.map((m) => m.text)
  }
  const say = (id, text) => hooks.prompt({ sessionID: id, messageID: "m", prompt: { text }, delivery: "steer" })

  await say("ses_two", "go")
  const first = await step("ses_two")
  assert.equal(first.length, 1)
  assert.match(first[0], /RULE-ONE/)
  assert.deepEqual(await step("ses_two"), [], "it stays in the conversation, so once")
  await hooks.compaction({ sessionID: "ses_two" })
  assert.match((await step("ses_two"))[0], /event="session.compact"/)
  await say("ses_sub", "look")
  assert.match((await step("ses_sub"))[0], /event="subagent.start"/)
  await hooks["experimental.idle"]({ sessionID: "ses_sub", background: [] })
  assert.equal(said.at(-1).sessionID, "ses_sub", "a subagent is asked before it hands back")
  await hooks["execute.after"]({ tool: "shell", sessionID: "ses_two", agent: "build", input: { command: "npm test" }, status: "completed", result: { output: { exitCode: 0 } } })
  await say("ses_long2", "go")
  await step("ses_long2")
  process.env.RCP_OPENCODE_NUDGE_MINUTES = "0.00001"
  await hooks["execute.after"]({ tool: "write", sessionID: "ses_long2", agent: "build", input: { path: "a.rs" }, status: "completed", result: {} })
  delete process.env.RCP_OPENCODE_NUDGE_MINUTES
  const asked = await step("ses_long2")
  assert.equal(asked.length, 1)
  assert.match(asked[0], /^RCP: .*checkpoint --session/)
  assert.deepEqual(await step("ses_long2"), [], "once")
  assert.match((await step("ses_forked"))[0], /RULE-ONE/, "started without a prompt")
  await say("ses_two", "2")
  await say("ses_two", "3")
  await hooks["experimental.idle"]({ sessionID: "ses_two", background: [{}] })
  assert.equal(said.length, 1, "something still runs")
  await hooks["experimental.idle"]({ sessionID: "ses_two", background: [] })
  assert.equal(said.length, 2)
  feed.push({ type: "session.execution.failed", data: { sessionID: "ses_two", error: { type: "x", status: 500 } } })
  wake?.()
  await new Promise((r) => setTimeout(r, 300))
  stop()
  wake?.()
}

// A transient metadata lookup failure must not permanently orphan a child.
{
  let attempts = 0
  const session = { get: async () => {
    if (++attempts === 1) throw new Error("temporarily unavailable")
    return { data: { directory: cwd } }
  } }
  const hooks = await plugin.server({client: { session }, directory: cwd})
  for (let i = 0; i < 3; ++i) {
    await hooks["chat.message"]({sessionID:"metadata"}, {message:{id:"m"}, parts:[]})
  }
  assert.equal(attempts, 2)
}
