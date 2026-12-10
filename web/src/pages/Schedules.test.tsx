import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import Schedules from "./Schedules.tsx"

const WINTER = {
  settings: {
    enabled: false, mode: "range", lowF: 40, highF: 70, targetF: 60, method: "manual", windowStart: 300, windowEnd: 480, windowDays: 127,
    mqttUrl: "mqtts://192.168.1.3:10101",
    mqttUser: "", mqttPassSet: true, mqttPrefix: "sentrymate/bingbong", mqttPin: "", mqttAllowPlain: false,
  },
  status: {
    state: "waiting", mqtt: "connected", mqttDetail: null, packTempMinC: 11, packTempMaxC: 13, tempAgeSecs: 30, canLive: true,
    inWindow: true, mode: "range", doneForToday: false, pluggedIn: true, pluggedInSource: "sentry-mate", gear: "P", gearSource: "sentry-mate",
    heating: false, heatingMethod: null, heatingSince: null, lastAction: null, lastActionAt: null, lastError: null,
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

/** Waits (briefly) for the winter card to load; its first fetch runs on a timer. */
async function winterLoaded(page: Awaited<ReturnType<typeof mount>>) {
  for (let i = 0; i < 50 && !page.container.querySelector('[aria-label="Topic prefix"]'); i++) {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
  }
}

test("warm once hides the range fields, shows the target and sends mode and target", async () => {
  const page = await mount(call => call.method === "PUT" ? Response.json(WINTER) : undefined)
  try {
    await winterLoaded(page)
    const q = (label: string) => page.container.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)
    let text = page.container.textContent ?? ""
    assert.match(text, /Heating always stops if the car is unplugged or shifted out of Park\./)
    assert.match(text, /Use the topic shown on Sentry Mate's broker page, e\.g\. sentrymate\/<car name>/)
    assert.doesNotMatch(text, /screenmate/i)
    assert.equal(q("Topic prefix")!.placeholder, "sentrymate/<car name>")
    assert.match(text, /Yes \(Sentry Mate\)/)
    assert.match(text, /Gear.*Park \(Sentry Mate\)/)
    assert.match(text, /Keep in range/)
    assert.ok(q("Heat when below") && q("Stop at"))
    assert.equal(q("Warm to"), null)
    assert.equal(page.button("Keep in range")!.getAttribute("aria-pressed"), "true")

    await act(async () => page.button("Warm once")!.click())
    assert.equal(q("Heat when below"), null)
    assert.equal(q("Stop at"), null)
    const target = q("Warm to")!
    assert.equal(target.value, "60")
    text = page.container.textContent ?? ""
    assert.match(text, /Warm once: when the window starts, heats until the battery is at least 60°F, then stops until the next window\./)
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(page.win.HTMLInputElement.prototype, "value")!.set!
      setter.call(target, "65")
      target.dispatchEvent(new page.win.Event("input", { bubbles: true }))
    })
    await act(async () => page.button("Save")!.click())
    const put = page.calls.find(c => c.method === "PUT")
    assert.deepEqual(put?.body, { mode: "once", targetF: 65 })
  } finally {
    await page.cleanup()
  }
})

test("warm once status says when it is done for today", async () => {
  const once = {
    settings: { ...WINTER.settings, mode: "once", targetF: 60 },
    status: { ...WINTER.status, state: "done", mode: "once", doneForToday: true, pluggedIn: false, pluggedInSource: "bluetooth", gear: null, gearSource: null },
  }
  const page = await mount(call => call.path.includes("/api/winter-precondition") ? Response.json(once) : undefined)
  try {
    await winterLoaded(page)
    const text = page.container.textContent ?? ""
    assert.match(text, /StatusDone for today/)
    assert.match(text, /Warm once · to 60°F/)
    assert.match(text, /This windowDone for today/)
    assert.match(text, /No \(Bluetooth\)/)
    assert.doesNotMatch(text, /Gear/)
    assert.equal(page.container.querySelector('[aria-label="Heat when below"]'), null)
  } finally {
    await page.cleanup()
  }
})

function typeInto(page: Awaited<ReturnType<typeof mount>>, input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(page.win.HTMLInputElement.prototype, "value")!.set!
  setter.call(input, value)
  input.dispatchEvent(new page.win.Event("input", { bubbles: true }))
}

test("warm once outside the window doesn't claim the window is not done", async () => {
  const once = {
    settings: { ...WINTER.settings, enabled: true, mode: "once", targetF: 60 },
    status: { ...WINTER.status, state: "outside-window", mode: "once", inWindow: false, doneForToday: false },
  }
  const page = await mount(call => call.path.includes("/api/winter-precondition") ? Response.json(once) : undefined)
  try {
    await winterLoaded(page)
    const text = page.container.textContent ?? ""
    assert.doesNotMatch(text, /Not done yet/)
    assert.doesNotMatch(text, /This window/)
    assert.match(text, /now outside/)
  } finally {
    await page.cleanup()
  }
})

test("switching mode drops a bad value typed in the field that goes off screen", async () => {
  const page = await mount(call => call.method === "PUT" ? Response.json(WINTER) : undefined)
  try {
    await winterLoaded(page)
    const q = (label: string) => page.container.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)
    await act(async () => typeInto(page, q("Heat when below")!, "90"))
    await act(async () => page.button("Warm once")!.click())
    await act(async () => page.button("Save")!.click())
    assert.doesNotMatch(page.container.textContent ?? "", /Heat when below must|Enter a temperature to heat below/)
    assert.deepEqual(page.calls.find(c => c.method === "PUT")?.body, { mode: "once" })

    // And the other way: a cleared target in warm once.
    page.calls.length = 0
    await act(async () => page.button("Warm once")!.click())
    await act(async () => typeInto(page, q("Warm to")!, ""))
    await act(async () => page.button("Keep in range")!.click())
    assert.ok(q("Heat when below"))
    await act(async () => page.button("Save")!.click())
    assert.doesNotMatch(page.container.textContent ?? "", /Enter a temperature to warm to/)
  } finally {
    await page.cleanup()
  }
})

test("warm once target in Celsius", async () => {
  const page = await mount(call => {
    if (call.path.includes("/api/setup/config")) return Response.json({ TEMPERATURE_UNIT: "C" })
    if (call.method === "PUT") return Response.json(WINTER)
    return undefined
  })
  try {
    await winterLoaded(page)
    for (let i = 0; i < 50 && !/°C/.test(page.container.textContent ?? ""); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    const q = (label: string) => page.container.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)
    await act(async () => page.button("Warm once")!.click())
    const target = q("Warm to")!
    assert.equal(target.value, "16")
    assert.match(page.container.textContent ?? "", /Warm to \(°C\)/)
    assert.match(page.container.textContent ?? "", /heats until the battery is at least 16°C, then stops/)
    await act(async () => typeInto(page, target, "18"))
    await act(async () => page.button("Save")!.click())
    assert.deepEqual(page.calls.find(c => c.method === "PUT")?.body, { mode: "once", targetF: 64 })
  } finally {
    await page.cleanup()
  }
})
