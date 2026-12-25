// Runs the OpenCode plugin against a real hub and a stand-in for OpenCode.

import assert from "node:assert/strict"
import { spawn } from "node:child_process"
import { once } from "node:events"
import { mkdtempSync, rmSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { createInterface } from "node:readline"
import { after, before, test } from "node:test"

const home = mkdtempSync(join(tmpdir(), "gossip-"))
let hub, url, prompt, close
const events = []
let nextEvent = () => {}
const instructions = {}
const synthetic = []

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms))

async function until(check) {
  for (let i = 0; i < 250; i++) {
    if (await check()) return
    await sleep(20)
  }
  assert.fail("timed out")
}

async function call(path, body) {
  const response = await fetch(`${url}/v1/${path}`, {
    method: body ? "POST" : "GET",
    headers: { "content-type": "application/json" },
    body: body && JSON.stringify(body),
  })
  return response.json()
}

const post = (message) =>
  call("post", { who: { session: "tester" }, topic: "t", message })
const state = async (name) => (await call("agents")).find((a) => a.name === name)?.state

function happen(type, data) {
  events.push({ type, data })
  nextEvent()
}

const ctx = {
  location: { directory: "/work/website" },
  session: {
    get: async ({ sessionID }) => ({
      id: sessionID,
      parentID: sessionID === "child" ? "parent" : undefined,
      location: { directory: "/work/website" },
    }),
    hook: async (_name, callback) => {
      prompt = (sessionID) => callback({ sessionID })
    },
    synthetic: async (message) => synthetic.push(message),
    instructions: {
      entry: { put: async ({ sessionID, value }) => (instructions[sessionID] = value) },
    },
  },
  event: {
    async *subscribe({ signal }) {
      while (!signal.aborted) {
        while (events.length) yield events.shift()
        await new Promise((resolve) => {
          nextEvent = resolve
          signal.addEventListener("abort", resolve, { once: true })
        })
      }
    },
  },
}

before(async () => {
  const env = { ...process.env, GOSSIP_HOME: home, GOSSIP_TOKEN: "", GOSSIP_URL: "" }
  hub = spawn("target/debug/gossip", ["serve", "--listen", "127.0.0.1:0"], {
    env,
    stdio: ["ignore", "ignore", "pipe"],
  })
  // The line can arrive in pieces.
  const [line] = await once(createInterface({ input: hub.stderr }), "line")
  url = line.match(/http:[^,]+/)[0]
  process.env.GOSSIP_URL = url
  delete process.env.GOSSIP_TOKEN
  await call("register", { session: "tester", client: "test", folder: "x", machine: "m" })
  const { default: plugin } = await import("../src/adapters/opencode.js")
  close = await plugin.setup(ctx)
})

after(() => {
  close?.()
  hub?.kill()
  rmSync(home, { recursive: true, force: true })
})

test("a session joins on its first prompt and learns its name", async () => {
  await prompt("s1")
  assert.match(instructions.s1, /You are "website-opencode"/)
  assert.equal(await state("website-opencode"), "working")
})

test("a mention reaches a working agent, once", async () => {
  await post("@website-opencode one")
  await until(() => synthetic.length === 1)
  assert.equal(synthetic[0].sessionID, "s1")
  assert.match(synthetic[0].text, /> @website-opencode one/)
})

test("a mention wakes an idle agent", async () => {
  happen("session.execution.succeeded", { sessionID: "s1" })
  await until(async () => (await state("website-opencode")) === "idle")
  await post("@website-opencode two")
  await until(() => synthetic.length === 2)
})

test("a mention waits while the agent is stopped by its user", async () => {
  happen("session.execution.interrupted", { sessionID: "s1", reason: "user" })
  await until(async () => (await state("website-opencode")) === "interrupted")
  await post("@website-opencode three")
  await sleep(300)
  assert.equal(synthetic.length, 2)
  await prompt("s1")
  await until(() => synthetic.length === 3)
})

test("subagents do not join", async () => {
  await prompt("child")
  assert.equal(instructions.child, undefined)
  assert.equal((await call("agents")).length, 2)
})

test("a second session is heard without waiting for the first", async () => {
  await prompt("s2")
  await post("@website-opencode-2 four")
  await until(() => synthetic.length === 4)
  assert.equal(synthetic[3].sessionID, "s2")
})
