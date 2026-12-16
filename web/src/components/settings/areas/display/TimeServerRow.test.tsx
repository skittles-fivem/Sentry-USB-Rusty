import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import { timeWarning, type TimeSync } from "../../../../lib/timeSync.ts"
import { TimeServerRow } from "./TimeServerRow.tsx"

const base: TimeSync = {
  synced: true, service: "systemd-timesyncd", setting: "", setting_used: true, service_file: null, server: "192.0.2.1", source: "router",
  source_file: null, file_server: null, server_synced: true, last_sync_ms: null, reachable: true, problem: null, show_warning: false,
}

async function draw(answer: (method: string, body: unknown) => Response, run: (dom: {
  text: () => string
  input: HTMLInputElement
  save: () => HTMLButtonElement | undefined
  type: (value: string) => Promise<void>
  click: (element: HTMLElement) => Promise<void>
  sent: unknown[]
}) => Promise<void>) {
  const win = new Window({ url: "http://localhost/settings" })
  const values = { window: win, document: win.document, navigator: win.navigator, Element: win.Element, HTMLElement: win.HTMLElement, IS_REACT_ACT_ENVIRONMENT: true }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const sent: unknown[] = []
  globalThis.fetch = async (input, init) => {
    assert.equal(String(input), "/api/system/time-sync")
    const body = init?.body ? JSON.parse(String(init.body)) : undefined
    if (init?.method === "PUT") sent.push(body)
    return answer(init?.method ?? "GET", body)
  }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)) })
  try {
    await act(async () => root.render(createElement(TimeServerRow)))
    await settle()
    const input = container.querySelector('input[aria-label="Time server"]') as HTMLInputElement
    await run({
      input, sent,
      text: () => container.textContent ?? "",
      save: () => [...container.querySelectorAll("button")].find((button) => button.textContent === "Save"),
      type: async (value) => {
        await act(async () => {
          Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value")!.set!.call(input, value)
          input.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event)
        })
      },
      click: async (element) => {
        await act(async () => element.click())
        await settle()
      },
    })
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
}

test("the warning shows only when the Pi says so", () => {
  assert.equal(timeWarning(null), null)
  assert.equal(timeWarning({ ...base, synced: false, reachable: false, problem: "no_answer" }), null)
  const warn = { ...base, synced: false, reachable: false, show_warning: true }
  assert.equal(timeWarning({ ...warn, problem: "no_answer" }), "Time server not reachable (UDP port 123 may be blocked by your router)")
  assert.match(timeWarning({ ...warn, problem: "name_lookup" })!, /name not found/)
  assert.match(timeWarning({ ...warn, problem: "not_set" })!, /its own clock is not set/)
})

test("a synced clock names its server, and a new one is saved with the result of asking it", async () => {
  await draw((method) => Response.json(method === "PUT"
    ? { ...base, setting: "192.0.2.7", server: "192.0.2.7", source: "setting", file_server: "192.0.2.5", server_synced: false, reachable: false, test: "no_answer" }
    : base), async (dom) => {
    assert.match(dom.text(), /Clock synced · 192\.0\.2\.1, from your router/)
    assert.doesNotMatch(dom.text(), /not reachable/)
    assert.equal(dom.save(), undefined, "nothing to save yet")
    await dom.type(" 192.0.2.7 ")
    await dom.click(dom.save()!)
    assert.deepEqual(dom.sent, [{ server: "192.0.2.7" }])
    assert.match(dom.text(), /Saved, but this time server does not answer/)
    assert.match(dom.text(), /Clock synced · trying 192\.0\.2\.7/, "the new server has not synced it")
    assert.match(dom.text(), /192\.0\.2\.5, set in a file on the Pi, stays in use too/)
    assert.equal(dom.save(), undefined)
  })
})

test("the warning mentions car control, and a refused value says why", async () => {
  await draw((method) => method === "PUT"
    ? Response.json({ error: "Enter one IP address or host name, such as 192.0.2.1 or time.example.com." }, { status: 400 })
    : Response.json({ ...base, synced: false, reachable: false, problem: "no_answer", show_warning: true, source: "default", server: "pool.example" }),
  async (dom) => {
    assert.match(dom.text(), /Clock not synced yet · pool\.example/)
    assert.match(dom.text(), /Time server not reachable \(UDP port 123 may be blocked by your router\)/)
    assert.match(dom.text(), /Car control refuses every command until the clock is synced/)
    assert.match(dom.text(), /The Pi asked your router and several internet time servers\. Allow outbound UDP port 123/)
    await dom.type("a b")
    await dom.click(dom.save()!)
    assert.match(dom.text(), /Enter one IP address or host name/)
    assert.equal(dom.input.value, "a b", "what was typed stays")
  })
})

test("another time service: the setting is off and says so", async () => {
  await draw(() => Response.json({ ...base, service: "ntpsec", setting_used: false, server: null, source: null }), async (dom) => {
    assert.equal(dom.input.disabled, true)
    assert.match(dom.text(), /keeps its clock with ntpsec/)
  })
})

test("another time service without an answer: the advice is one that can be followed", async () => {
  const other = { ...base, synced: false, server_synced: false, service: "ntpsec", setting_used: false, service_file: "/etc/ntpsec/ntp.conf",
    server: null, source: null, reachable: false, problem: "no_answer", show_warning: true }
  await draw(() => Response.json(other), async (dom) => {
    assert.match(dom.text(), /Time server not reachable/)
    assert.match(dom.text(), /Allow outbound UDP port 123 in your router, or set a time server that answers in \/etc\/ntpsec\/ntp\.conf on the Pi\./)
    assert.doesNotMatch(dom.text(), /several internet time servers/)
  })
})

test("no time service: that is the reason, and a saved server is not confirmed", async () => {
  const off = { ...base, synced: false, server_synced: false, service: null, server: null, source: null, reachable: null, problem: "no_service", show_warning: true }
  await draw((method) => Response.json(method === "PUT" ? { ...off, setting: "192.0.2.7", test: "answered" } : off), async (dom) => {
    assert.match(dom.text(), /No time service is running on this Pi/)
    assert.doesNotMatch(dom.text(), /several internet time servers/)
    await dom.type("192.0.2.7")
    await dom.click(dom.save()!)
    assert.match(dom.text(), /Saved, but no time service is running on this Pi\./)
    assert.doesNotMatch(dom.text(), /This time server answers/)
  })
})

test("the router itself as the time server is named as such", async () => {
  await draw(() => Response.json({ ...base, source: "gateway" }), async (dom) => {
    assert.match(dom.text(), /Clock synced · 192\.0\.2\.1, your router/)
  })
})
