__MARK__
// It gives each session what you asked RCP to remember, and asks the agent to save its work.
// `rcp setup remove opencode` takes it out. Running setup again replaces it, so don't edit it.
// Works with OpenCode 1.18.29 and newer, and with OpenCode 2.
import { spawn } from "node:child_process"
import { randomBytes } from "node:crypto"
import { resolve } from "node:path"

const BIN = "__BIN__"
const HOME = "__HOME__"

// Ask rcp-opencode. RCP must never hold a session up, so every failure is an empty answer.
function ask(event) {
  return new Promise((done) => {
    let out = ""
    let timer
    const end = () => {
      clearTimeout(timer)
      try {
        done(JSON.parse(out) || {})
      } catch {
        done({})
      }
    }
    try {
      const p = spawn(BIN, ["hook"], { env: { ...process.env, RCP_HOME: HOME }, stdio: ["pipe", "pipe", "ignore"], windowsHide: true })
      timer = setTimeout(() => p.kill(), 10_000)
      p.on("error", end)
      p.on("close", end)
      p.stdin.on("error", () => {})
      p.stdout.setEncoding("utf8")
      p.stdout.on("data", (d) => (out += d))
      p.stdin.end(JSON.stringify(event))
    } catch {
      end()
    }
  })
}

// What RCP keeps about a session while OpenCode runs. `look` finds the session it was started
// by and its folder; without an answer it counts as a session of its own.
function track(sessions, id, cwd, look) {
  let s = sessions.get(id)
  if (!s) {
    s = { id, fresh: true, bound: false, waiting: false, queue: [], packet: "" }
    s.turn = 0
    s.metadata = () => s.info ??= look().then((i) => ({ parent: i?.parent, cwd: i?.cwd || cwd })).catch(() => {
      s.info = undefined
      return { cwd }
    })
    sessions.set(id, s)
  }
  return s
}

async function send(s, event, more) {
  const turn = s.turn
  const { parent, cwd } = await s.metadata()
  const r = await ask({ event, session_id: s.id, parent_id: parent, cwd, ...more })
  if (turn !== s.turn) return {}
  if (typeof r?.bound !== "boolean") {
    s.waiting = true
    if (event === "prompt") s.fresh = true
    return {}
  }
  if (!r.bound) {
    s.packet = ""
    s.queue.length = 0
  }
  s.bound = r.bound
  s.waiting = r.waiting === true
  return r
}

async function prompt(s, text, agent) {
  s.turn++
  const fresh = s.fresh
  s.fresh = false
  return send(s, "prompt", { prompt: text, agent, fresh })
}

// Only which file or command, never contents or output.
async function tool(s, name, args, ok, files) {
  if (!s.bound) return {}
  const { cwd } = await s.metadata()
  const a = args && typeof args === "object" ? args : {}
  const at = (f) => resolve(cwd ?? "", f)
  const patch = String(a.patchText ?? a.patch ?? "")
  const named = [a.filePath, a.path, ...(files ?? []), ...Array.from(patch.matchAll(/^\*\*\* (?:Add File|Update File|Delete File|Move to): (.+)$/gm), (m) => m[1].trim())]
  return send(s, "tool", {
    tool: name,
    ok,
    args: { command: typeof a.command === "string" ? a.command : undefined, files: named.filter((f) => typeof f === "string" && f).map(at) },
  })
}

// ---------------------------------------------------------------- OpenCode 1

// The packet goes into the system prompt of every call, so a compaction can't drop it. What is
// said once goes into the user's message as a part of its own.
async function server(ctx) {
  const sessions = new Map()
  const of = (id) =>
    track(sessions, id, ctx.directory, async () => {
      const { data } = await ctx.client.session.get({ path: { id } })
      return { parent: data?.parentID, cwd: data?.directory }
    })

  async function idle(s) {
    // OpenCode can say this twice for one turn, for example after an error.
    if (!s.bound || !s.working) return
    const turn = s.turn
    s.working = false
    const { parent } = await s.metadata()
    // A subagent has already handed its answer back, so it can't be asked to go on.
    const { followup } = await send(s, "idle", { agent: s.agent, can_continue: !s.aborted && !parent })
    if (!followup || turn !== s.turn) return
    s.nudge = followup
    await ctx.client.session.promptAsync({
      path: { id: s.id },
      body: { agent: s.agent, model: s.model, parts: [{ type: "text", text: followup, synthetic: true }] },
    })
  }

  return {
    "chat.message": async (input, output) => {
      const s = of(input.sessionID)
      s.agent = output.message.agent ?? input.agent
      s.model = output.message.model ?? input.model
      const text = output.parts.filter((p) => p.type === "text").map((p) => p.text).join("\n")
      s.working = true
      s.aborted = false
      if (s.nudge && text === s.nudge) {
        s.nudge = undefined
        return
      }
      s.nudge = undefined
      const r = await prompt(s, text, s.agent)
      if (r.packet) s.packet = r.packet
      if (r.context) {
        output.parts.push({
          id: "prt_" + Date.now().toString(16).padStart(12, "0") + randomBytes(7).toString("hex"),
          sessionID: input.sessionID,
          messageID: output.message.id,
          type: "text",
          text: r.context,
          synthetic: true,
        })
      }
    },
    "experimental.chat.system.transform": async (input, output) => {
      const s = input.sessionID && sessions.get(input.sessionID)
      if (!s) return
      // Naming the chat and writing its summary are calls of their own, not the agent's.
      if (/^You are a title generator/.test(output.system[0] ?? "")) return
      if (s.compacting) {
        s.compacting = false
        return
      }
      if (s.bound || s.waiting) {
        const r = await send(s, "step", { agent: s.agent })
        // An older packet still beats a note that RCP didn't answer.
        s.packet = r.packet || s.packet || r.context || ""
      }
      if (s.packet) output.system.push(s.packet)
    },
    "experimental.session.compacting": async (input) => {
      const s = of(input.sessionID)
      s.compacting = true
      if (s.bound) await send(s, "compacting")
    },
    "tool.execute.after": async (input, output) => {
      const s = sessions.get(input.sessionID)
      if (!s) return
      const m = output?.metadata ?? {}
      const ok = typeof m.exit === "number" ? m.exit === 0 : m.exit === undefined ? true : undefined
      const r = await tool(s, input.tool, input.args, ok, (Array.isArray(m.files) ? m.files : []).map((f) => f?.movePath ?? f?.filePath))
      // A request to save, for the model to read with the result.
      if (r.context && typeof output?.output === "string") output.output += "\n\n" + r.context
    },
    event: async ({ event }) => {
      const p = event.properties ?? {}
      const s = sessions.get(p.sessionID ?? p.info?.id)
      if (!s) return
      if (event.type === "session.error") {
        s.aborted = p.error?.name === "MessageAbortedError"
        if (s.aborted || !s.working) return
        s.working = false
        if (s.bound) await send(s, "error", { status: p.error?.data?.statusCode })
      } else if (event.type === "session.idle") {
        await idle(s)
      } else if (event.type === "session.deleted") {
        sessions.delete(s.id)
        if (s.bound) await send(s, "deleted")
      }
    },
  }
}

// ---------------------------------------------------------------- OpenCode 2

// Before each model call a plugin may add messages, which stay in the conversation. That step
// also runs right after a compaction, so a packet goes in once per occasion.
async function setup(ctx) {
  // OpenCode 1 calls this too, with less in it. `server` does the work there.
  if (!ctx?.session?.hook) return
  const sessions = new Map()
  const of = (id) =>
    track(sessions, id, ctx.location?.directory, async () => {
      const i = await ctx.session.get({ sessionID: id })
      return { parent: i?.parentID, cwd: i?.location?.directory }
    })
  const keep = (s, r) => {
    for (const text of [r.packet, r.context]) if (text) s.queue.push(text)
  }

  await ctx.session.hook("prompt", async (e) => {
    const s = of(e.sessionID)
    keep(s, await prompt(s, e.prompt?.text ?? "", s.agent))
  })
  await ctx.session.hook("experimental.step", async (e) => {
    const s = of(e.sessionID)
    // A session can start work without a prompt, for example when it was forked.
    if (s.fresh) keep(s, await prompt(s, null, s.agent))
    else if (s.bound || s.waiting) keep(s, await send(s, "step", { agent: s.agent }))
    for (const text of s.queue.splice(0)) e.messages.push({ text })
  })
  await ctx.session.hook("compaction", async (e) => {
    const s = of(e.sessionID)
    if (s.bound) await send(s, "compacting")
  })
  await ctx.session.hook("experimental.idle", async (e) => {
    const s = of(e.sessionID)
    if (!s.bound) return
    const { followup } = await send(s, "idle", { agent: s.agent, can_continue: !e.background?.length })
    if (followup) await ctx.session.synthetic({ sessionID: e.sessionID, text: followup, description: "RCP: save a checkpoint" })
  })
  await ctx.tool.hook("execute.after", async (e) => {
    const s = of(e.sessionID)
    s.agent = e.agent
    const exit = e.result?.output?.exitCode
    const ok = e.status === "error" ? false : e.input?.background === true ? undefined : typeof exit === "number" ? exit === 0 : true
    // A request to save goes in before the next model call.
    keep(s, await tool(s, e.tool, e.input, ok))
  })

  const stop = new AbortController()
  const events = async () => {
    for await (const e of ctx.event.subscribe({ types: ["session.execution.failed", "session.deleted"], signal: stop.signal })) {
      const s = sessions.get(e.data?.sessionID)
      if (!s) continue
      if (e.type === "session.deleted") sessions.delete(s.id)
      if (s.bound) await send(s, e.type === "session.deleted" ? "deleted" : "error", { status: e.data.error?.status })
    }
  }
  let timer
  const reconnect = async () => {
    try { await events() } catch { /* transient disconnect */ }
    if (!stop.signal.aborted) timer = setTimeout(reconnect, 1000)
  }
  void reconnect()
  return () => { clearTimeout(timer); stop.abort() }
}

export default { id: "rcp", server, setup }
