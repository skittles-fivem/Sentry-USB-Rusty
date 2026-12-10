import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import Schedules from "./Schedules.tsx"

const WINTER = {
  settings: {
    enabled: false, lowF: 40, highF: 70, method: "manual", windowStart: 300, windowEnd: 480, windowDays: 127,
    mqttUrl: "mqtts://broker.local:8883",
    mqttUser: "", mqttPassSet: true, mqttPrefix: "screenmate", mqttPin: "", mqttAllowPlain: false,
  },
  status: {
    state: "waiting", mqtt: "connected", mqttDetail: null, packTempMinC: 11, packTempMaxC: 13, tempAgeSecs: 30, canLive: true,
    inWindow: true, pluggedIn: true, heating: false, heatingMethod: null, heatingSince: null, lastAction: null, lastActionAt: null, lastError: null,
    manualPreconStatus: null, manualPreconStatusAt: null,
  },
}

const SCHEDULES = {
  charge: [{
    id: 7, name: "", daysOfWeek: 62, startEnabled: true, startTime: 1380, endEnabled: true, endTime: 360,
    oneTime: false, enabled: true, latitude: 45.5, longitude: -122.6,
  }],
  precondition: [],
  maxCharge: 10,
  maxPrecondition: 10,
  carLocation: { latitude: 45.5, longitude: -122.6 },
}

type Call = { path: string; method: string; body: unknown }

async function mount(answer: (call: Call) => Response | undefined) {
  const win = new Window({ url: "http://localhost/schedules" })
  const values = { window: win, document: win.document, navigator: win.navigator, IS_REACT_ACT_ENVIRONMENT: true }
  const originals = Object.keys(values).map(key => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const calls: Call[] = []
  globalThis.fetch = async (input, init) => {
    const call = { path: String(input), method: init?.method ?? "GET", body: init?.body ? JSON.parse(String(init.body)) : null }
    calls.push(call)
    const custom = answer(call)
    if (custom) return custom
    if (call.path.includes("/api/setup/config")) return Response.json({ TEMPERATURE_UNIT: "F" })
    if (call.path.includes("/api/winter-precondition")) return Response.json(WINTER)
    return Response.json(SCHEDULES)
  }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div"); win.document.body.append(container)
  const root = createRoot(container)
  await act(async () => root.render(createElement(MemoryRouter, null, createElement(Schedules))))
  const button = (text: string) => [...win.document.querySelectorAll("button")].find(b => b.textContent?.trim() === text)
  return {
    win, container, calls, button,
    async cleanup() {
      await act(async () => root.unmount()); globalThis.fetch = oldFetch
      for (const [key, descriptor] of originals) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
      win.close()
    },
  }
}

test("a sleeping car offers to wake, then lists and toggles schedules", async () => {
  let woken = false
  const page = await mount(call => {
    if (call.path === "/api/schedules" && !woken) return Response.json({ error: "car asleep", asleep: true }, { status: 502 })
    if (call.path === "/api/schedules?wake=1") woken = true
    if (call.method === "POST") return Response.json({ ok: true, id: 7 })
    return undefined
  })
  try {
    assert.match(page.container.textContent ?? "", /The car is asleep\./)
    await act(async () => page.button("Wake and load")!.click())
    assert.ok(page.calls.some(c => c.path === "/api/schedules?wake=1"))
    const text = page.container.textContent ?? ""
    assert.match(text, /Weekdays/)
    assert.match(text, /1 of 10/)
    assert.match(text, /No precondition schedules\./)
    await act(async () => page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!.click())
    const post = page.calls.find(c => c.method === "POST")
    assert.equal(post?.path, "/api/schedules/charge")
    assert.deepEqual(post?.body, { ...SCHEDULES.charge[0], enabled: false })
  } finally {
    await page.cleanup()
  }
})

test("Bluetooth not ready points to pairing in Settings", async () => {
  const page = await mount(call => call.path.startsWith("/api/schedules")
    ? Response.json({ error: "Bluetooth isn't paired." }, { status: 409 }) : undefined)
  try {
    assert.match(page.container.textContent ?? "", /Bluetooth isn't paired\..*Check Bluetooth pairing in Settings/)
  } finally {
    await page.cleanup()
  }
})

test("winter settings wait for Save and send only what changed", async () => {
  const page = await mount(call => call.method === "PUT" ? Response.json(WINTER) : undefined)
  try {
    assert.match(page.container.textContent ?? "", /Waiting \(battery 52°F\)/)
    assert.equal(page.button("Save")!.disabled, true)
    const low = page.container.querySelector<HTMLInputElement>('[aria-label="Heat when below"]')!
    assert.equal(low.value, "40")
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(page.win.HTMLInputElement.prototype, "value")!.set!
      setter.call(low, "35")
      low.dispatchEvent(new page.win.Event("input", { bubbles: true }))
    })
    await act(async () => page.button("Clear")!.click())
    assert.ok(!page.calls.some(c => c.method === "PUT"))
    await act(async () => page.button("Save")!.click())
    const put = page.calls.find(c => c.method === "PUT")
    assert.deepEqual(put?.body, { lowF: 35, mqttPass: "" })
  } finally {
    await page.cleanup()
  }
})

test("winter method, time window and days are sent; there is no check interval", async () => {
  const page = await mount(call => call.method === "PUT" ? Response.json(WINTER) : undefined)
  try {
    const text = page.container.textContent ?? ""
    assert.match(text, /never wakes the car/)
    assert.match(text, /2026\.44 or newer/)
    assert.doesNotMatch(text, /Check a sleeping car/)
    assert.equal(page.container.querySelector('[aria-label="Check a sleeping car every"]'), null)
    const manual = page.button("Manual battery preconditioning (recommended)")!
    assert.equal(manual.getAttribute("aria-pressed"), "true")
    await act(async () => page.button("Climate")!.click())
    const start = page.container.querySelector<HTMLInputElement>('[aria-label="Window start"]')!
    assert.equal(start.value, "05:00")
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(page.win.HTMLInputElement.prototype, "value")!.set!
      setter.call(start, "22:30")
      start.dispatchEvent(new page.win.Event("input", { bubbles: true }))
    })
    await act(async () => page.button("Weekdays")!.click())
    await act(async () => page.button("Save")!.click())
    const put = page.calls.find(c => c.method === "PUT")
    assert.deepEqual(put?.body, { method: "climate", windowStart: 1350, windowDays: 62 })
  } finally {
    await page.cleanup()
  }
})
