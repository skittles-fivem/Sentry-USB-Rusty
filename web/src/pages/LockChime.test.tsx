import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import LockChime from "./LockChime.tsx"

test("a chime is reported on the car's drive only once it is there, and asks first out of Park", async () => {
  const win = new Window({ url: "http://localhost/" })
  const values = { window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, IS_REACT_ACT_ENVIRONMENT: true }
  const previous = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const driving = true
  let car_sync: { state: string; error: string | null } = { state: "idle", error: null }
  let cleared = 0
  const saves: Record<string, unknown>[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (url.endsWith("/lockchime/list")) return Response.json({ sounds: [{ name: "a.wav", size: 1, active: true }, { name: "b.wav", size: 1, active: false }], active_name: "a.wav", active_set: true, ass_active_name: "", ass_active_set: false, car_sync, driving })
    if (url.endsWith("/random-config")) {
      const stored = { enabled: true, mode: "scheduled", interval: "weekly", hour: 7, day: 3, has_rtc: true, has_ble: false }
      if (!init?.method) return Response.json(stored)
      saves.push(JSON.parse(String(init.body)))
      return Response.json({ ...stored, ...saves.at(-1) })
    }
    if (url.endsWith("/clear-active")) { cleared++; car_sync = { state: "pending", error: null }; return Response.json({ success: true }) }
    return Response.json({})
  }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div")
  win.document.body.append(container)
  const root = createRoot(container)
  const text = () => win.document.body.textContent
  const press = async (label: string) => {
    const found = [...win.document.body.querySelectorAll("button")].find((b) => b.textContent?.trim() === label)
    assert.ok(found, label)
    await act(async () => { found.click(); await new Promise((r) => setTimeout(r, 10)) })
  }
  try {
    await act(async () => { root.render(createElement(LockChime)); await new Promise((r) => setTimeout(r, 10)) })
    await press("Clear")
    assert.match(text(), /The car isn't in Park/)
    assert.equal(cleared, 0)
    await press("Change it now")
    assert.equal(cleared, 1)
    assert.match(text(), /Waiting for the car's drive/)
    car_sync = { state: "failed", error: "the cam disk is in use on the Pi" }
    await act(async () => { await new Promise((r) => setTimeout(r, 3100)) })
    assert.match(text(), /did not reach the car's drive: the cam disk is in use on the Pi/)
    // The schedule's hour and day are sent with every save.
    await act(async () => [...container.querySelectorAll("h2")].find((h) => h.textContent === "Random Mode")!.click())
    await press("Mon")
    assert.equal(saves.at(-1)?.hour, 7)
    assert.equal(saves.at(-1)?.day, 1)
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of previous) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
