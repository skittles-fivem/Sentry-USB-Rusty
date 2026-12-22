import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import { resetConfigDraftForTests } from "../../../../lib/settings/configDraft.ts"
import { AreaScopeContext } from "../../rows/rowContext.ts"

test("a restore is asked for under the tapped backup, and a failure keeps the Pi's own words", async () => {
  const win = new Window({ url: "http://localhost/settings" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage, Element: win.Element, HTMLElement: win.HTMLElement,
    Event: win.Event, IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value })
  const oldFetch = globalThis.fetch
  const posts: string[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (init?.method === "POST") { posts.push(url); return Response.json({ error: "Failed to write config: no space" }, { status: 500 }) }
    if (url.startsWith("/api/system/backups")) return Response.json(["2026-12-10", "2026-12-09"].map((date) => ({ date, timestamp: `${date}T10:00:00Z`, location: "ssd", size: 10, filename: "x" })))
    return Response.json({ config: {} })
  }
  resetConfigDraftForTests()
  const { BackupRestore } = await import("./BackupRestore.tsx")
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 30)) })
  const buttons = (label: string) => [...win.document.querySelectorAll("button")].filter((b) => b.textContent?.trim() === label) as unknown as HTMLButtonElement[]
  const click = async (b: HTMLButtonElement) => { await act(async () => b.click()); await settle() }
  try {
    await act(async () => root.render(createElement(MemoryRouter, {}, createElement(AreaScopeContext.Provider, { value: { area: "system", filter: null, actionsSlot: null } }, createElement(BackupRestore)))))
    await settle()
    assert.match(container.textContent!, /This Pi/)
    assert.doesNotMatch(container.textContent!, /Local SSD/)
    await click(buttons("Restore")[0])
    assert.deepEqual(posts, [], "asked first")
    const text = container.textContent!
    const question = [...container.querySelectorAll("button")].find((b) => /restore/i.test(b.textContent ?? "") && b.textContent?.trim() !== "Restore")
    assert.ok(question, "the confirmation")
    assert.ok(text.indexOf(question.textContent!) < text.lastIndexOf("10 B") || text.indexOf(question.textContent!) < text.lastIndexOf("This Pi"), "above the next backup")
    await click(question)
    assert.equal(posts.length, 1)
    await act(async () => { await new Promise((resolve) => setTimeout(resolve, 3200)) })
    assert.match(container.textContent!, /Failed to write config: no space/, "still there")
    await click(buttons("Dismiss")[0])
    assert.doesNotMatch(container.textContent!, /Failed to write config/)
  } finally {
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})
