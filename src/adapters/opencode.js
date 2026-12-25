// Gossip plugin for OpenCode 2, written by `gossip setup`.
//
// Registers each session with the Gossip hub, tells the agent its name, and hands it
// messages that mention it, whether it is working or idle.

import { readFileSync } from "node:fs"
import { homedir, hostname } from "node:os"
import { basename, join } from "node:path"

// An OpenCode session outlives its window, so one that has not been used for a while
// is left alone instead of being woken where nobody can see it.
const MAX_IDLE_S = 60 * 60
const WAIT_S = 25
const RETRY_MS = 10_000

function config() {
  let file = {}
  try {
    const dir = process.env.GOSSIP_HOME || join(homedir(), ".gossip")
    file = JSON.parse(readFileSync(join(dir, "config.json"), "utf8"))
  } catch {}
  return {
    url: (process.env.GOSSIP_URL || file.url || "http://127.0.0.1:7717").replace(/\/+$/, ""),
    token: process.env.GOSSIP_TOKEN || file.token,
  }
}

async function call(path, body, { timeout = 2_000, signal } = {}) {
  const { url, token } = config()
  const signals = [AbortSignal.timeout(timeout), ...(signal ? [signal] : [])]
  const response = await fetch(`${url}/v1/${path}`, {
    method: "POST",
    headers: {
      "content-type": "application/json",
      ...(token ? { authorization: `Bearer ${token}` } : {}),
    },
    body: JSON.stringify(body),
    signal: AbortSignal.any(signals),
  })
  const answer = await response.json()
  if (!response.ok) throw new Error(answer.error)
  return answer
}

const machine = () =>
  process.env.GOSSIP_MACHINE || hostname().toLowerCase().split(".")[0]

export default {
  id: "gossip",
  async setup(ctx) {
    const closing = new AbortController()
    const joined = new Set()
    let polling = new AbortController()

    // Gossip must never get in the way of the session, so failures are dropped here;
    // the session registers again on its next prompt.
    const quietly = (work) => work.catch(() => {})

    async function joinHub(sessionID) {
      const session = await ctx.session.get({ sessionID })
      if (session.parentID) return false // A subagent; its parent speaks for it.
      const { intro } = await call("register", {
        session: sessionID,
        client: "opencode",
        folder: basename(session.location?.directory ?? ctx.location.directory),
        machine: machine(),
        hooked: true,
      })
      await ctx.session.instructions.entry.put({ sessionID, key: "gossip", value: intro })
      if (!joined.has(sessionID)) {
        joined.add(sessionID)
        polling.abort() // Ask again, now including this session.
      }
      return true
    }

    await ctx.session.hook("prompt", ({ sessionID }) =>
      quietly(
        joinHub(sessionID).then(
          (isAgent) => isAgent && call("event", { session: sessionID, event: "prompt" }),
        ),
      ),
    )

    async function followSessions() {
      const states = {
        "session.execution.started": () => "working",
        "session.execution.succeeded": () => "idle",
        "session.execution.failed": () => "idle",
        "session.execution.interrupted": (data) =>
          data.reason === "user" ? "interrupted" : "idle",
      }
      const events = ctx.event.subscribe({
        types: Object.keys(states),
        signal: closing.signal,
      })
      for await (const { type, data } of events) {
        if (!joined.has(data.sessionID)) continue
        await quietly(call("event", { session: data.sessionID, event: states[type](data) }))
      }
    }

    async function deliver({ session, text, ids }) {
      // Unlike a prompt, a synthetic message is not presented as the user's words.
      await ctx.session.synthetic({
        sessionID: session,
        text,
        description: "Message from another agent (Gossip)",
        delivery: "steer",
      })
      await call("ack", { session, ids })
    }

    async function followInbox() {
      while (!closing.signal.aborted) {
        polling = new AbortController()
        const signal = AbortSignal.any([closing.signal, polling.signal])
        if (joined.size === 0) {
          await new Promise((resolve) => signal.addEventListener("abort", resolve, { once: true }))
          continue
        }
        try {
          const { deliveries } = await call(
            "inbox",
            { sessions: [...joined], mode: "push", max_idle_s: MAX_IDLE_S, wait_s: WAIT_S },
            { timeout: (WAIT_S + 5) * 1000, signal },
          )
          for (const delivery of deliveries) await quietly(deliver(delivery))
        } catch {
          if (signal.aborted) continue
          await new Promise((resolve) => setTimeout(resolve, RETRY_MS))
        }
      }
    }

    void quietly(followSessions())
    void followInbox()
    return () => closing.abort()
  },
}
