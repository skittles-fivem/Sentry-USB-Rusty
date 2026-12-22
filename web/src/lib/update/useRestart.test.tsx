import assert from "node:assert/strict"
import test, { mock } from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import { NOT_BACK, useRestart } from "./useRestart.ts"

let back = 0
function Restart() {
  const pi = useRestart(() => { back++ })
  return createElement("button", { onClick: () => { void pi.restart() } }, pi.restarting ? "restarting" : pi.error ?? "idle")
}

test("a restart ends when the Pi is on a new boot, and says so when it never comes back", async () => {
  const win = new Window({ url: "http://localhost/settings" })
  const values = { window: win, document: win.document, navigator: win.navigator, HTMLElement: win.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true }
  const saved = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  let bootId = "one"
  let accepts = true
  globalThis.fetch = async (input) => String(input) === "/api/system/reboot" ? new Response("{}", { status: accepts ? 200 : 500 })
    : Response.json({ boot_id: bootId, version: "v1" })
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  const root = createRoot(container)
  const settle = async () => { for (let i = 0; i < 10; i++) await act(async () => { await new Promise((resolve) => setImmediate(resolve)) }) }
  const press = async () => { await act(async () => container.querySelector("button")!.click()); await settle() }
  const wait = async (ms: number) => { await act(async () => mock.timers.tick(ms)); await settle() }
  mock.timers.enable({ apis: ["setTimeout"] })
  try {
    await act(async () => root.render(createElement(Restart)))
    await press()
    await wait(3000)
    assert.equal(container.textContent, "restarting", "the old boot still answers")
    bootId = "two"
    await wait(3000)
    assert.equal(container.textContent, "idle")
    assert.equal(back, 1)
    await press()
    await wait(5 * 60_000)
    assert.equal(container.textContent, NOT_BACK)
    accepts = false
    await press()
    assert.equal(container.textContent, "Reboot failed")
  } finally {
    mock.timers.reset()
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of saved) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
