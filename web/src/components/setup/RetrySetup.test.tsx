import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import { RetrySetup } from "./RetrySetup.tsx"

test("a retry that would erase a drive asks first, and other refusals are shown", async () => {
  const win = new Window()
  const values = { window: win, document: win.document, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const runs: string[] = []
  let refusal: Response | null = null
  globalThis.fetch = async (url, init) => {
    assert.equal(String(url), "/api/setup/run")
    const body = String(init?.body ?? "")
    runs.push(body)
    if (refusal) return refusal
    return body === JSON.stringify({ confirm_erase: ["data"] }) ? Response.json({ status: "started" })
      : Response.json({ error: "Confirm it first.", erases: [{ id: "data", key: "DATA_DRIVE", label: "External data drive", reason: "It is erased." }] }, { status: 409 })
  }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const click = (label: string) => act(async () => {
    const button = [...container.querySelectorAll("button")].find(item => item.textContent === label)
    assert.ok(button, `expected a "${label}" button`)
    button.click()
    await new Promise(resolve => setTimeout(resolve, 10))
  })
  let started = 0
  try {
    await act(async () => root.render(createElement(RetrySetup, { onStarted: () => { started++ } })))
    refusal = Response.json({ error: "A USB drive is being prepared." }, { status: 409 })
    await click("Retry setup")
    assert.match(container.textContent ?? "", /A USB drive is being prepared/)

    refusal = null
    await click("Retry setup")
    assert.match(container.textContent ?? "", /External data drive: It is erased\./)
    await click("Cancel")
    assert.deepEqual([runs, started], [["", ""], 0])

    await click("Retry setup")
    await click("Delete data & retry")
    assert.deepEqual([runs.at(-1), started], [JSON.stringify({ confirm_erase: ["data"] }), 1])
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
