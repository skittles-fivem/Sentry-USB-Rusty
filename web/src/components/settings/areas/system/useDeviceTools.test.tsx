import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import type { PiStatus } from "../../../../lib/api.ts"
import { restartNote } from "../../../../lib/restartNote.ts"
import { useDeviceTools } from "./useDeviceTools.ts"

function Tools({ active }: { active: "yes" | "no" | null }) {
  const tools = useDeviceTools(active ? ({ drives_active: active } as PiStatus) : null, async () => {})
  return createElement("div", null,
    createElement("button", { disabled: !tools.usbReady, onClick: () => { void tools.toggleUsb() } }, tools.usbLabel),
    createElement("p", null, tools.error))
}

test("the USB button sends the state it names, asks before disconnecting and shows the Pi's reason", async () => {
  const win = new Window({ url: "http://localhost/settings" })
  const values = { window: win, document: win.document, navigator: win.navigator, HTMLElement: win.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true }
  const saved = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const bodies: string[] = []
  let answer = () => Response.json({ success: true })
  globalThis.fetch = async (_input, init) => { bodies.push(String(init?.body)); return answer() }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  const root = createRoot(container)
  const show = (active: "yes" | "no" | null) => act(async () => root.render(createElement(Tools, { active })))
  const press = () => act(async () => { container.querySelector("button")!.click(); await new Promise((resolve) => setTimeout(resolve, 5)) })
  try {
    await show(null)
    assert.equal(container.querySelector("button")!.disabled, true, "nothing to ask for before the state is known")
    await show("yes")
    await press()
    assert.deepEqual(bodies, [], "the first press only asks")
    assert.equal(container.querySelector("button")!.textContent, "Stop recording and disconnect")
    await press()
    assert.deepEqual(bodies, ['{"connected":false}'])
    await show("no")
    assert.equal(container.querySelector("button")!.textContent, "Connect to car")
    answer = () => Response.json({ error: "The Pi is working on the drive." }, { status: 409 })
    await press()
    assert.equal(bodies.at(-1), '{"connected":true}')
    assert.equal(container.querySelector("p")!.textContent, "The Pi is working on the drive.")
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of saved) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
})

test("a restart says what it interrupts", () => {
  const general = "The car's drive disconnects for a few minutes."
  assert.equal(restartNote({ archiving: false, cameraWroteSecs: 4000 }), general)
  assert.equal(restartNote({ archiving: false, cameraWroteSecs: -1 }), general, "unknown is not recording")
  assert.equal(restartNote({ archiving: true, cameraWroteSecs: 5 }), `${general} An archive is running and will be cut off. The car is recording now.`)
})
