import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement, Fragment } from "react"
import { Window } from "happy-dom"
import { resetBuildInfoForTests } from "../../hooks/useBuildInfo.ts"
import { holdReloadWhile } from "../../lib/holdReload.ts"
import { resetPageVersionForTests } from "../../lib/update/pageVersion.ts"
import { VersionLabel } from "./DeveloperBuild.tsx"

const OLD = "v3.28.10-test.1"
const NEW = "v3.28.10-test.2"
const PAGE = (name: string) => `<!doctype html><script type="module" crossorigin src="/assets/${name}.js"></script>`

type Reply = Record<string, unknown> | null

class Socket {
  static OPEN = 1
  static CONNECTING = 0
  static last: Socket | null = null
  readyState = 0
  onopen: (() => void) | null = null
  onclose: (() => void) | null = null
  constructor() { Socket.last = this }
  close() { this.readyState = 3; this.onclose?.() }
  send() {}
}

/** The websocket opens. */
async function connect() {
  const { wsClient } = await import("../../lib/ws.ts")
  wsClient.connect()
  const socket = Socket.last!
  await act(async () => { socket.readyState = 1; socket.onopen!(); await new Promise((resolve) => setTimeout(resolve, 10)) })
}

/**
 * An open page: `pi.version` is what the Pi answers (null: signed out), `pi.page` the page it serves
 * (null: cannot be read), `pi.away` leaves every request without an answer.
 */
async function openPage(run: (page: {
  win: Window
  pi: { version: Reply; page: string | null; away: boolean }
  reloads: () => number
  versionReads: () => number
  notice: () => Element | null
  showTab: () => Promise<void>
  reopen: () => Promise<void>
}) => Promise<void>, start: Reply = { version: OLD, running_version: OLD }) {
  const win = new Window({ url: "http://localhost/" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, sessionStorage: win.sessionStorage,
    WebSocket: Socket, IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const pi: { version: Reply; page: string | null; away: boolean } = { version: start, page: "index-old", away: false }
  let reads = 0
  let reloads = 0
  globalThis.fetch = async (input, init) => {
    if (pi.away) return new Promise((_, reject) => init?.signal?.addEventListener("abort", () => reject(new Error("aborted"))))
    if (String(input) === "/") return pi.page === null ? new Response("", { status: 502 }) : new Response(PAGE(pi.page))
    assert.equal(String(input), "/api/system/version")
    assert.equal(init?.cache, "no-store")
    reads++
    return pi.version ? Response.json(pi.version) : new Response("", { status: 401 })
  }
  Object.defineProperty(win.location, "reload", { configurable: true, value: () => { reloads++ } })
  const script = win.document.createElement("script")
  script.setAttribute("type", "module")
  script.setAttribute("src", "/assets/index-old.js")
  // Added without loading: only its name matters here.
  Object.defineProperty(win.document, "querySelector", { configurable: true, value: (selector: string) =>
    selector.startsWith("script") ? (script.matches(selector) ? script : null) : win.document.body.querySelector(selector) })

  const { createRoot } = await import("react-dom/client")
  const { UpdatedNotice } = await import("./UpdatedNotice.tsx")
  const container = win.document.createElement("div")
  win.document.body.append(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 10)) })
  let root = createRoot(container)
  const open = async () => {
    resetBuildInfoForTests()
    resetPageVersionForTests()
    root = createRoot(container)
    await act(async () => root.render(createElement(Fragment, {}, createElement(VersionLabel), createElement(UpdatedNotice))))
    await settle()
  }
  try {
    await open()
    await run({
      win, pi, reloads: () => reloads, versionReads: () => reads,
      notice: () => container.querySelector('[role="status"]') as unknown as Element | null,
      showTab: async () => { win.document.dispatchEvent(new win.Event("visibilitychange")); await settle() },
      reopen: async () => { await act(async () => root.unmount()); await open() },
    })
  } finally {
    await act(async () => root.unmount())
    const { wsClient } = await import("../../lib/ws.ts")
    wsClient.disconnect()
    globalThis.fetch = oldFetch
    resetBuildInfoForTests()
    resetPageVersionForTests()
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
}

test("an open page reloads itself once when the Pi runs another version", async () => {
  await openPage(async ({ pi, reloads, notice, showTab, reopen }) => {
    await showTab()
    assert.equal(reloads(), 0, "same version")
    pi.version = { version: NEW, running_version: NEW }
    await showTab()
    await showTab()
    assert.equal(reloads(), 1)
    assert.equal(notice(), null)

    // Should the browser bring back the old page all the same: no second reload.
    pi.page = "index-new"
    await reopen()
    await showTab()
    assert.equal(reloads(), 1, "never a reload loop")
    assert.match(notice()!.textContent, /Sentry USB was updated/)
    ;(notice()!.querySelector("button") as HTMLButtonElement).click()
    assert.equal(reloads(), 2, "the button still reloads")
  })
})

test("a websocket that comes back asks for the version, the first connection does not", async () => {
  await openPage(async ({ pi, reloads, versionReads }) => {
    const before = versionReads()
    await connect()
    assert.equal(versionReads(), before)
    pi.version = { version: NEW, running_version: NEW }
    await act(async () => Socket.last!.close())
    await connect()
    assert.equal(reloads(), 1)
  })
})

test("the first connection asks too when the version could not be read while the page loaded", async () => {
  await openPage(async ({ pi, reloads }) => {
    pi.version = { version: NEW, running_version: NEW }
    pi.page = "index-new"
    await connect()
    assert.equal(reloads(), 1)
  }, null)
})

test("the first connection asks too when the page could not be compared while it loaded", async () => {
  await openPage(async ({ pi, reloads, reopen }) => {
    pi.version = { version: NEW, running_version: NEW }
    pi.page = null
    await reopen()
    assert.equal(reloads(), 0)
    pi.page = "index-new"
    await connect()
    assert.equal(reloads(), 1)
  })
})

test("a look that waits for a Pi that was away does not swallow the one when it is back", async () => {
  await openPage(async ({ pi, reloads, showTab }) => {
    await connect()
    await act(async () => Socket.last!.close())
    pi.away = true
    await showTab()
    pi.away = false
    pi.version = { version: NEW, running_version: NEW }
    await connect()
    assert.equal(reloads(), 1)
  })
})

test("a version that is only installed, with the old program still running, changes nothing", async () => {
  await openPage(async ({ pi, reloads, notice, showTab }) => {
    pi.version = { version: NEW, running_version: OLD }
    await showTab()
    assert.equal(reloads(), 0)
    assert.equal(notice(), null)
    pi.version = { version: NEW, running_version: NEW }
    await showTab()
    assert.equal(reloads(), 1, "after the restart")
  })
})

test("a page whose first version read comes after the update still notices that it is old", async () => {
  await openPage(async ({ pi, reloads, showTab }) => {
    pi.version = { version: NEW, running_version: NEW }
    pi.page = "index-new"
    await showTab()
    assert.equal(reloads(), 1)
  }, null)
})

test("nothing typed, changed or open is lost: the notice shows instead", async () => {
  const holds: Record<string, (win: Window) => () => void> = {
    "a focused box": (win) => {
      const box = win.document.createElement("input")
      win.document.body.append(box)
      box.focus()
      return () => box.remove()
    },
    "a changed box": (win) => {
      const box = win.document.createElement("input")
      win.document.body.append(box)
      box.dispatchEvent(new win.Event("input", { bubbles: true }))
      return () => box.remove()
    },
    "an open dialog": (win) => {
      const dialog = win.document.createElement("div")
      dialog.setAttribute("role", "dialog")
      win.document.body.append(dialog)
      return () => dialog.remove()
    },
    "work that asks for it": () => holdReloadWhile(() => true),
  }
  for (const [name, hold] of Object.entries(holds)) {
    await openPage(async ({ win, pi, reloads, notice, showTab }) => {
      const release = hold(win)
      pi.version = { version: NEW, running_version: NEW }
      await showTab()
      assert.equal(reloads(), 0, name)
      assert.match(notice()?.textContent ?? "", /Sentry USB was updated/, name)
      release()
      await showTab()
      assert.equal(reloads(), 1, `${name}: gone, so the next look reloads`)
    })
  }
})
