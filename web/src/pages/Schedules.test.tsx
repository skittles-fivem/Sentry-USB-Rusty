import assert from "node:assert/strict"
import test from "node:test"
import { act as reactAct, createElement } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import { reloadHeld } from "../lib/holdReload.ts"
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

const BATTERY = {
  items: [{
    schedule: {
      id: 1700000000, name: "Work", enabled: true, daysOfWeek: 62, oneTime: false, startTime: 360, times: { fri: 450 },
      maxMinutes: 30, targetF: null, startBelowF: null,
    },
    status: { state: "idle", nextRun: null, error: null },
  }],
  maxSchedules: 20,
  sentryMateConfigured: true,
  coldestF: 50,
}

type Call = { path: string; method: string; body: unknown }

/**
 * act(), then waits until the page stops changing: what a request or a timer
 * started can end after act() on a busy machine.
 */
async function act(run: () => unknown) {
  await reactAct(async () => { await run() })
  for (let same = 0, rounds = 0, before = ""; same < 3 && rounds < 200; rounds++) {
    await reactAct(async () => { await new Promise(resolve => setTimeout(resolve, 2)) })
    const now = globalThis.document?.body?.innerHTML ?? ""
    same = now === before ? same + 1 : 0
    before = now
  }
}

/**
 * An answer whose body is there at once. Reading a real Response takes several
 * turns of the event loop, and on a busy machine act() ends before that.
 */
const ReadyResponse = {
  json: (data: unknown, init?: ResponseInit) => {
    const text = JSON.stringify(data), status = init?.status ?? 200
    return { ok: status < 300, status, statusText: "", headers: new Headers(), text: async () => text, json: async () => JSON.parse(text) as unknown }
  },
}

async function mount(answer: (call: Call) => Response | Promise<Response> | undefined) {
  const win = new Window({ url: "http://localhost/schedules" })
  const values = { window: win, document: win.document, navigator: win.navigator, Response: ReadyResponse, IS_REACT_ACT_ENVIRONMENT: true }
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
    if (call.path.startsWith("/api/battery-heat")) return Response.json({ ...BATTERY, ok: true })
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

test("a sleeping car's last known schedules show, read only, until it is woken", async () => {
  const atMs = Date.now()
  const page = await mount(call => call.path === "/api/schedules"
    ? Response.json({ error: "car asleep", asleep: true, last: { atMs, charge: SCHEDULES.charge, precondition: [], leftOut: 1 } }, { status: 502 }) : undefined)
  try {
    const text = page.container.textContent ?? ""
    assert.match(text, /Last read .*\. The car is asleep\./)
    assert.match(text, /Weekdays/)
    assert.match(text, /1 schedule isn't in this copy/)
    const toggle = page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!
    assert.equal(toggle.disabled, true)
    assert.equal(page.container.querySelector<HTMLButtonElement>('[aria-label="Edit Charge"]')!.disabled, true)
    assert.ok(!page.calls.some(c => c.path.includes("wake=1")), "nothing woke the car")
    await act(async () => page.button("Wake the car to edit")!.click())
    assert.equal(page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!.disabled, false)
  } finally {
    await page.cleanup()
  }
})

test("the heating warm-up has a Stop beside its status, and its settings are folded", async () => {
  const heating = { ...WINTER, status: { ...WINTER.status, state: "heating", heating: true, heatingMethod: "climate" } }
  const page = await mount(call => {
    if (call.path === "/api/winter-precondition/test") return Response.json({ ok: true })
    return call.path.includes("/api/winter-precondition") ? Response.json(heating) : undefined
  })
  try {
    await winterLoaded(page)
    const settings = [...page.container.querySelectorAll("details")].find(d => d.querySelector("summary")?.textContent === "Settings")!
    assert.equal(settings.open, false)
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Stop the warm-up\'s heating"]')!.click())
    assert.deepEqual(page.calls.find(c => c.path.endsWith("/test"))?.body, { action: "stop", method: "climate" })
    assert.match(page.container.textContent ?? "", /Stopped\. The car accepted it\./)
  } finally {
    await page.cleanup()
  }
})

test("a car schedule change sends the page's list version; a stale page reloads and says why (Q106)", async () => {
  const sync = { ver: 12, n: 3, shared: false, tz: null, tzUnknown: false, sentMs: null,
    carRead: { state: "ok", okMs: 1, unaddressable: 0 }, items: {}, unconfirmed: null, origin: "pi", atMs: 1, paired: false }
  const page = await mount(call => {
    if (call.path === "/api/schedules") return Response.json({ ...SCHEDULES, sync })
    if (call.method === "POST" && call.path === "/api/schedules/charge") {
      return Response.json({ error: "changed", changed: true, ver: 13 }, { status: 409 })
    }
    if (call.method === "DELETE") return Response.json({ error: "Car schedules can be changed only in Park", notInPark: true }, { status: 409 })
    return undefined
  })
  try {
    const loads = () => page.calls.filter(c => c.path === "/api/schedules").length
    const before = loads()
    await act(async () => page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!.click())
    const post = page.calls.find(c => c.method === "POST")
    assert.deepEqual(post?.body, { ...SCHEDULES.charge[0], enabled: false, ver: 12 })
    assert.match(page.container.textContent ?? "", /changed on the Pi or in the car since the page loaded/)
    assert.ok(loads() > before, "the list is reloaded")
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
    assert.match(page.container.textContent ?? "", /Waiting \(battery 51.8°F\)/)
    assert.match(page.container.textContent ?? "", /51.8°F coldest · 55.4°F warmest/)
    assert.equal(page.button("Save")!.disabled, true)
    const low = page.container.querySelector<HTMLInputElement>('[aria-label="Heat when below"]')!
    assert.equal(low.value, "40")
    assert.equal(reloadHeld(), false)
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(page.win.HTMLInputElement.prototype, "value")!.set!
      setter.call(low, "35")
      low.dispatchEvent(new page.win.Event("input", { bubbles: true }))
    })
    assert.equal(reloadHeld(), true, "an updated page must not reload itself over it")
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

test("after Test now the car's battery preconditioning status shows with its time", async () => {
  let started = false
  const heating = { ...WINTER, status: { ...WINTER.status, state: "heating", heating: true, heatingMethod: "manual", manualPreconStatus: "Heating", manualPreconStatusAt: 1700000000 } }
  const page = await mount(call => {
    if (call.path === "/api/winter-precondition/test") { started = true; return Response.json({ ok: true, verb: "manual-precondition-start", message: "sent" }) }
    if (call.path.includes("/api/winter-precondition") && started) return Response.json(heating)
    return undefined
  })
  try {
    await winterLoaded(page)
    assert.doesNotMatch(page.container.textContent ?? "", /Battery preconditioning/)
    await act(async () => page.button("Start heating")!.click())
    for (let i = 0; i < 50 && !/Battery preconditioning/.test(page.container.textContent ?? ""); i++) {
      await act(async () => { await new Promise(r => setTimeout(r, 10)) })
    }
    const text = page.container.textContent ?? ""
    assert.match(text, /Started\. The car accepted it\./)
    assert.match(text, /Battery preconditioningHeating the battery · \d/)
  } finally {
    await page.cleanup()
  }
})

test("Start heating under a hold shows that the heating now runs as a test (Q117)", async () => {
  const msg = "Heating was already on, so nothing was sent. It now runs as a test and stops by itself within 30 minutes"
  const page = await mount(call => {
    if (call.path === "/api/winter-precondition/test") return Response.json({ ok: true, verb: "test", already: true, message: msg })
    return undefined
  })
  try {
    await winterLoaded(page)
    await act(async () => page.button("Start heating")!.click())
    for (let i = 0; i < 50 && !(page.container.textContent ?? "").includes(msg); i++) {
      await act(async () => { await new Promise(r => setTimeout(r, 10)) })
    }
    const text = page.container.textContent ?? ""
    assert.ok(text.includes(msg), text)
    assert.doesNotMatch(text, /Started\. The car accepted it\./)
  } finally {
    await page.cleanup()
  }
})

test("a hold taken on an unsynced clock says it lasts until the clock syncs (Q116)", async () => {
  const held = { ...WINTER, status: { ...WINTER.status, held: true, heldUntilClockSet: true } }
  const page = await mount(call => call.path.includes("/api/winter-precondition") ? Response.json(held) : undefined)
  try {
    await winterLoaded(page)
    assert.equal(page.container.querySelector('[data-testid="winter-held"]')?.textContent, " · Stopped until the Pi's clock syncs over the internet, or until you switch the warm-up off and on")
  } finally {
    await page.cleanup()
  }
})

test("a save that ends a hold says heating may start now, another one does not (Q122)", async () => {
  for (const holdLifted of [true, false]) {
    const page = await mount(call => call.method === "PUT" && call.path.includes("/api/winter-precondition")
      ? Response.json({ ...WINTER, settings: { ...WINTER.settings, enabled: !WINTER.settings.enabled }, holdLifted })
      : undefined)
    try {
      await winterLoaded(page)
      const card = [...page.container.querySelectorAll("section")].find(s => (s.textContent ?? "").includes("Winter battery warm-up"))!
      const toggle = card.querySelector<HTMLElement>('[role="switch"], input[type="checkbox"]')!
      await act(async () => toggle.click())
      const save = [...card.querySelectorAll("button")].find(b => b.textContent === "Save")!
      assert.equal(save.disabled, false)
      await act(async () => save.click())
      for (let i = 0; i < 50 && !save.disabled; i++) await act(async () => { await new Promise(r => setTimeout(r, 10)) })
      assert.equal(/Heating may start now/.test(page.container.textContent ?? ""), holdLifted)
    } finally {
      await page.cleanup()
    }
  }
})

test("a start with no answer is shown as maybe heating, not as heating", async () => {
  const maybe = { ...WINTER, status: { ...WINTER.status, maybeHeating: "climate" } }
  const page = await mount(call => call.path.includes("/api/winter-precondition") ? Response.json(maybe) : undefined)
  try {
    await winterLoaded(page)
    const text = page.container.textContent ?? ""
    assert.match(text, /The car did not answer a start, so it may be heating/)
    assert.doesNotMatch(text, /Heating with/)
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

/** Waits (briefly) for the battery heat list; its first fetch runs on a timer. */
async function batteryLoaded(page: Awaited<ReturnType<typeof mount>>) {
  for (let i = 0; i < 50 && !/Battery heat schedules\d|of 20/.test(page.container.textContent ?? ""); i++) {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
  }
}

function inDialog(page: Awaited<ReturnType<typeof mount>>) {
  const dialog = page.win.document.querySelector('[role="dialog"]') as unknown as HTMLElement
  const button = (text: string) => [...dialog.querySelectorAll("button")].find(b => b.textContent?.trim() === text) as HTMLButtonElement | undefined
  const input = (label: string) => dialog.querySelector<HTMLInputElement>(`[aria-label="${label}"]`)
  return { dialog, button, input }
}

test("battery heat schedules list with status, toggle, run now and delete", async () => {
  const page = await mount(() => undefined)
  try {
    await batteryLoaded(page)
    const text = page.container.textContent ?? ""
    assert.match(text, /Battery heat schedules/)
    assert.match(text, /1 of 20/)
    assert.match(text, /Weekdays · 6:00 AM · Fri 7:30 AM · up to 30 min/)
    assert.match(text, /Idle/)
    await act(async () => page.container.querySelector<HTMLInputElement>('[aria-label="Work enabled"]')!.click())
    const toggle = page.calls.find(c => c.method === "POST" && c.path === "/api/battery-heat")
    assert.deepEqual(toggle?.body, { ...BATTERY.items[0].schedule, enabled: false })
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Run Work now"]')!.click())
    assert.ok(page.calls.some(c => c.method === "POST" && c.path === "/api/battery-heat/1700000000/run"))
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Delete Work"]')!.click())
    assert.match(page.win.document.body.textContent ?? "", /“Work” will be removed from this Pi\./)
    await act(async () => inDialog(page).button("Delete")!.click())
    assert.ok(page.calls.some(c => c.method === "DELETE" && c.path === "/api/battery-heat/1700000000"))
  } finally {
    await page.cleanup()
  }
})

test("a heating battery heat schedule offers Stop and says until when", async () => {
  const heating = {
    ...BATTERY,
    items: [{ ...BATTERY.items[0], status: { state: "heating", since: 1_800_000_000, until: 1_800_001_800, nextRun: null, error: null } }],
  }
  const page = await mount(call => call.path.startsWith("/api/battery-heat") ? Response.json({ ...heating, ok: true }) : undefined)
  try {
    await batteryLoaded(page)
    assert.match(page.container.textContent ?? "", /Heating since .*, until .* at the latest/)
    assert.equal(page.container.querySelector('[aria-label="Run Work now"]'), null)
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Stop Work"]')!.click())
    assert.ok(page.calls.some(c => c.method === "POST" && c.path === "/api/battery-heat/1700000000/stop"))
  } finally {
    await page.cleanup()
  }
})

test("a deleted schedule whose stop still fails says that the Pi keeps trying", async () => {
  const stopping = { ...BATTERY, items: [], stopping: [{ id: 1700000000, name: "Work" }, { id: 1700000001, name: "" }], stopFailed: [] }
  const page = await mount(call => call.path.startsWith("/api/battery-heat") ? Response.json(stopping) : undefined)
  try {
    await batteryLoaded(page)
    const text = page.container.textContent ?? ""
    assert.match(text, /“Work” was deleted\. The Pi is still trying to stop its heating\./)
    assert.match(text, /“Battery heat” was deleted\./)
    assert.doesNotMatch(text, /Check the car/)
  } finally {
    await page.cleanup()
  }
})

test("a deleted schedule whose heating may still be on is said until the owner puts it away", async () => {
  let seen = false
  const failed = { ...BATTERY, items: [], stopFailed: [{ id: 1700000000, name: "Work", at: 1_800_000_000 }] }
  const page = await mount(call => {
    if (!call.path.startsWith("/api/battery-heat")) return undefined
    seen ||= call.path.endsWith("/seen")
    return Response.json({ ...failed, stopFailed: seen ? [] : failed.stopFailed, ok: true })
  })
  try {
    await batteryLoaded(page)
    const said = /“Work” was deleted, but the Pi could not confirm that its heating stopped \(.+\)\. Check the car\./
    assert.match(page.container.textContent ?? "", said)
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Dismiss the message about Work"]')!.click())
    assert.ok(page.calls.some(c => c.method === "POST" && c.path === "/api/battery-heat/1700000000/seen"))
    assert.doesNotMatch(page.container.textContent ?? "", said)
  } finally {
    await page.cleanup()
  }
})

test("a stopped battery heat run whose stop the car refused offers Run now and Stop", async () => {
  const refused = {
    ...BATTERY,
    items: [{ ...BATTERY.items[0], status: { state: "error", reason: "stopped", detail: "The car refused to stop battery heating: no", at: 1_800_000_000, maybeHeating: true, nextRun: null, error: null } }],
  }
  const page = await mount(call => call.path.startsWith("/api/battery-heat") ? Response.json({ ...refused, ok: true }) : undefined)
  try {
    await batteryLoaded(page)
    assert.match(page.container.textContent ?? "", /so it may be heating/)
    for (const [label, path] of [["Run Work now", "run"], ["Stop Work", "stop"]]) {
      await act(async () => page.container.querySelector<HTMLButtonElement>(`[aria-label="${label}"]`)!.click())
      assert.ok(page.calls.some(c => c.method === "POST" && c.path === `/api/battery-heat/1700000000/${path}`))
    }
  } finally {
    await page.cleanup()
  }
})

test("the add modal's third type adds a battery heat schedule with per-day times and optional limits", async () => {
  const page = await mount(() => undefined)
  try {
    await batteryLoaded(page)
    await act(async () => page.button("Add schedule")!.click())
    let d = inDialog(page)
    assert.deepEqual([...d.dialog.querySelectorAll("button[aria-pressed]")].slice(0, 3).map(b => b.textContent), ["Charge", "Precondition", "Battery heat (Pi)"])
    await act(async () => d.button("Battery heat (Pi)")!.click())
    d = inDialog(page)
    const text = d.dialog.textContent ?? ""
    assert.match(text, /Heats only the battery using Tesla's battery preconditioning\. Run by this Pi, not stored in the car\. Only while plugged in; stops if unplugged or shifted out of Park\./)
    assert.match(text, /2 hours at the latest/)
    assert.match(text, /Sentry Mate, configured in Winter battery warm-up/)
    assert.equal(d.input("Latitude"), null, "no location for the Pi's schedules")
    await act(async () => typeInto(page, d.input("Name")!, "Work"))
    await act(async () => d.button("Weekdays")!.click())
    // One time per selected day.
    const same = [...d.dialog.querySelectorAll("label")].find(l => l.textContent === "Same time every day")!
    await act(async () => (page.win.document.getElementById(same.getAttribute("for")!) as unknown as HTMLInputElement).click())
    assert.equal(d.input("Sat start time"), null)
    assert.equal(d.input("Mon start time")!.value, "06:00")
    await act(async () => typeInto(page, d.input("Tue start time")!, "05:15"))
    await act(async () => typeInto(page, d.input("Heat for up to")!, ""))
    await act(async () => typeInto(page, d.input("Stop at battery temperature")!, "60"))
    await act(async () => d.button("Save")!.click())
    const post = page.calls.find(c => c.method === "POST" && c.path === "/api/battery-heat")
    assert.deepEqual(post?.body, {
      id: 0, name: "Work", enabled: true, daysOfWeek: 62, oneTime: false, startTime: 360, times: { tue: 315 },
      maxMinutes: null, targetF: 60, startBelowF: null,
    })
    assert.equal(page.win.document.querySelector('[role="dialog"]'), null, "closed after saving")
  } finally {
    await page.cleanup()
  }
})

test("battery heat validation: minutes range, and start-below needs Sentry Mate", async () => {
  const page = await mount(call => call.path.startsWith("/api/battery-heat") && call.method === "GET"
    ? Response.json({ ...BATTERY, sentryMateConfigured: false }) : undefined)
  try {
    await batteryLoaded(page)
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Edit Work"]')!.click())
    const d = inDialog(page)
    // Editing keeps the per-day time.
    assert.equal(d.input("Fri start time")!.value, "07:30")
    assert.equal(d.input("Heat for up to")!.value, "30")
    await act(async () => typeInto(page, d.input("Heat for up to")!, "200"))
    await act(async () => d.button("Save")!.click())
    assert.match(d.dialog.textContent ?? "", /Heat for up to must be 5 to 120 minutes/)
    await act(async () => typeInto(page, d.input("Heat for up to")!, "45"))
    await act(async () => typeInto(page, d.input("Start only below")!, "50"))
    await act(async () => d.button("Save")!.click())
    assert.match(d.dialog.textContent ?? "", /needs Sentry Mate/)
    assert.ok(!page.calls.some(c => c.method === "POST"))
  } finally {
    await page.cleanup()
  }
})

test("battery heat can be added while the car's schedules can't be read", async () => {
  const page = await mount(call => call.path.startsWith("/api/schedules")
    ? Response.json({ error: "Bluetooth isn't paired." }, { status: 409 }) : undefined)
  try {
    await batteryLoaded(page)
    await act(async () => page.button("Add schedule")!.click())
    // Battery heat is what can be added now, so the form starts there.
    let d = inDialog(page)
    assert.equal(d.button("Battery heat (Pi)")!.getAttribute("aria-pressed"), "true")
    await act(async () => d.button("Charge")!.click())
    d = inDialog(page)
    assert.match(d.dialog.textContent ?? "", /The car's schedules couldn't be read/)
    assert.equal(d.button("Save")!.disabled, true)
    await act(async () => d.button("Battery heat (Pi)")!.click())
    d = inDialog(page)
    assert.equal(d.button("Save")!.disabled, false)
    await act(async () => d.button("Save")!.click())
    const post = page.calls.find(c => c.method === "POST")
    assert.equal(post?.path, "/api/battery-heat")
    assert.deepEqual(post?.body, {
      id: 0, name: "", enabled: true, daysOfWeek: 127, oneTime: false, startTime: 360, times: {},
      maxMinutes: 30, targetF: null, startBelowF: null,
    })
  } finally {
    await page.cleanup()
  }
})

test("battery heat temperatures in Celsius: saved in °F, shown and checked in °C", async () => {
  const saved = {
    ...BATTERY,
    items: [{ ...BATTERY.items[0], schedule: { ...BATTERY.items[0].schedule, targetF: 50, startBelowF: 41 } }],
  }
  const page = await mount(call => {
    if (call.path.includes("/api/setup/config")) return Response.json({ TEMPERATURE_UNIT: "C" })
    if (call.path.startsWith("/api/battery-heat")) return Response.json({ ...saved, ok: true })
    return undefined
  })
  try {
    await batteryLoaded(page)
    for (let i = 0; i < 50 && !/stop at 10°C/.test(page.container.textContent ?? ""); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    assert.match(page.container.textContent ?? "", /below 5°C · stop at 10°C/)
    await act(async () => page.container.querySelector<HTMLButtonElement>('[aria-label="Edit Work"]')!.click())
    const d = inDialog(page)
    assert.equal(d.input("Stop at battery temperature")!.value, "10")
    assert.equal(d.input("Start only below")!.value, "5")
    assert.match(d.dialog.textContent ?? "", /Stop at battery temperature \(°C\)/)
    // Out of range: the limits in °C.
    await act(async () => typeInto(page, d.input("Stop at battery temperature")!, "40"))
    await act(async () => d.button("Save")!.click())
    assert.match(d.dialog.textContent ?? "", /must be between 0°C and 38°C/)
    await act(async () => typeInto(page, d.input("Start only below")!, "5"))
    await act(async () => typeInto(page, d.input("Stop at battery temperature")!, "10"))
    await act(async () => d.button("Save")!.click())
    const post = page.calls.find(c => c.method === "POST" && c.path === "/api/battery-heat")
    assert.equal((post?.body as { startBelowF: number }).startBelowF, 41)
    assert.equal((post?.body as { targetF: number }).targetF, 50)
  } finally {
    await page.cleanup()
  }
})

test("a one-time battery heat schedule keeps its days for switching back to Weekly", async () => {
  const page = await mount(() => undefined)
  try {
    await batteryLoaded(page)
    await act(async () => page.button("Add schedule")!.click())
    let d = inDialog(page)
    await act(async () => d.button("Battery heat (Pi)")!.click())
    d = inDialog(page)
    await act(async () => d.button("Weekdays")!.click())
    await act(async () => d.button("One time")!.click())
    await act(async () => d.button("Save")!.click())
    const post = page.calls.find(c => c.method === "POST" && c.path === "/api/battery-heat")
    assert.equal((post?.body as { daysOfWeek: number; oneTime: boolean }).daysOfWeek, 62)
    assert.equal((post?.body as { oneTime: boolean }).oneTime, true)
  } finally {
    await page.cleanup()
  }
  // Editing a saved one-time schedule and switching to Weekly shows its days.
  const once = { ...BATTERY, items: [{ ...BATTERY.items[0], schedule: { ...BATTERY.items[0].schedule, oneTime: true, times: {} } }] }
  const edit = await mount(call => call.path.startsWith("/api/battery-heat") ? Response.json({ ...once, ok: true }) : undefined)
  try {
    await batteryLoaded(edit)
    await act(async () => edit.container.querySelector<HTMLButtonElement>('[aria-label="Edit Work"]')!.click())
    const d = inDialog(edit)
    await act(async () => d.button("Weekly")!.click())
    const pressed = [...d.dialog.querySelectorAll("button[aria-pressed='true']")].map(b => b.textContent)
    assert.ok(!pressed.includes("Sun") && !pressed.includes("Sat"), `weekend not picked: ${pressed.join(",")}`)
    assert.ok(pressed.includes("Mon") && pressed.includes("Fri"))
  } finally {
    await edit.cleanup()
  }
})

test("Add schedule while the car's schedules load says so, then uses the car's location", async () => {
  let release = () => {}
  const loaded = new Promise<void>(resolve => { release = resolve })
  const page = await mount(call => call.path === "/api/schedules"
    ? loaded.then(() => Response.json(SCHEDULES)) : undefined)
  try {
    await batteryLoaded(page)
    await act(async () => page.button("Add schedule")!.click())
    let d = inDialog(page)
    assert.match(d.dialog.textContent ?? "", /Loading the car's schedules…/)
    assert.doesNotMatch(d.dialog.textContent ?? "", /couldn't be read/)
    assert.equal(d.button("Save")!.disabled, true)
    await act(async () => { release(); await loaded })
    for (let i = 0; i < 50 && !/Car's current location/.test(inDialog(page).dialog.textContent ?? ""); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    d = inDialog(page)
    assert.match(d.dialog.textContent ?? "", /Car's current location/)
    assert.equal(d.input("Latitude"), null)
    assert.equal(d.button("Save")!.disabled, false)
  } finally {
    await page.cleanup()
  }
})

test("the sync chip, origin badges, needs fixing and a test from Sentry Mate show", async () => {
  const sentMs = Date.now() - 12_000
  const sync = {
    ver: 412, n: 231, shared: true, tz: "Europe/Amsterdam", tzUnknown: false, sentMs,
    carRead: { state: "asleep", okMs: Date.now() - 60_000, unaddressable: 1 },
    items: {
      "ch-7": { ver: 410, origin: "car", atMs: Date.now() - 120_000 },
      "bh-1700000000": { ver: 412, origin: "sm", atMs: Date.now() - 30_000 },
      "wu": { ver: 411, origin: "sm", atMs: Date.now() - 30_000 },
    },
    unconfirmed: null, origin: "sm", atMs: Date.now() - 30_000, paired: true,
  }
  const winter = {
    ...WINTER,
    status: { ...WINTER.status, state: "heating", heating: true, heatingMethod: "climate", test: true, testFrom: "sentry-mate", testEndsInSecs: 1500, lastAction: "released" },
  }
  const battery = {
    ...BATTERY,
    items: [
      { ...BATTERY.items[0], needsFixing: true },
      { ...BATTERY.items[0], schedule: { ...BATTERY.items[0].schedule, id: 1700000001, name: "Extra" }, overLimit: true },
    ],
  }
  const page = await mount(call => {
    if (call.path === "/api/carlink/sched") return Response.json(sync)
    if (call.path.includes("/api/winter-precondition")) return Response.json(winter)
    if (call.path.startsWith("/api/battery-heat")) return Response.json(battery)
    return undefined
  })
  try {
    for (let i = 0; i < 50 && !/Shared with Sentry Mate/.test(page.container.textContent ?? ""); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    const text = page.container.textContent ?? ""
    assert.match(text, /Shared with Sentry Mate · list v412 · sent 1\d s ago/)
    assert.match(text, /Car copy as of .*\(car asleep\)/)
    assert.match(text, /1 schedule in the car can't be shown in Sentry Mate/)
    assert.match(text, /Changed in the car or Tesla app · 2 min ago/)
    assert.match(text, /Set from Sentry Mate · 30 s ago/)
    assert.match(text, /Needs fixing/)
    assert.match(text, /Over the limit of \d+: delete another schedule/)
    assert.match(text, /Test \(from Sentry Mate\) · ends in 25 min at the latest/)
    assert.match(text, /Climate was left on because the car is not in Park/)
  } finally {
    await page.cleanup()
  }
})

test("not paired hides the chip; a group switched off says how to share", async () => {
  const base = {
    ver: 3, n: 0, shared: false, tz: "Europe/Amsterdam", tzUnknown: false, sentMs: null,
    carRead: { state: "never", okMs: null, unaddressable: 0 }, items: {}, unconfirmed: null, origin: "pi", atMs: 0,
  }
  let sync: Record<string, unknown> = { ...base, paired: false, notShared: "unpaired" }
  const page = await mount(call => call.path === "/api/carlink/sched" ? Response.json(sync) : undefined)
  try {
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)) })
    assert.equal(page.container.querySelector('[data-testid="sync-chip"]'), null)
    sync = { ...base, paired: true, notShared: "group_off" }
    await act(async () => page.button("Refresh")!.click())
    for (let i = 0; i < 50 && !page.container.querySelector('[data-testid="sync-chip"]'); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    assert.match(page.container.textContent ?? "", /Not shared: turn on Schedules in Settings › Sentry Mate control/)
  } finally {
    await page.cleanup()
  }
})

test("a car edit not read back yet says so", async () => {
  const page = await mount(call => call.method === "POST" && call.path === "/api/schedules/charge"
    ? Response.json({ ok: true, id: 7, readBack: false, message: "Sent; not read back yet" }) : undefined)
  try {
    for (let i = 0; i < 50 && !page.container.querySelector('[aria-label="Charge enabled"]'); i++) {
      await act(async () => { await new Promise(resolve => setTimeout(resolve, 10)) })
    }
    await act(async () => page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!.click())
    assert.match(page.container.textContent ?? "", /Sent; not read back yet\. The Pi checks it at the next read of the car\./)
  } finally {
    await page.cleanup()
  }
})

test("winter: a poll the Pi answered before a save cannot put the old settings back", async () => {
  let hold: Promise<void> | null = null
  let release: () => void = () => {}
  const saved = { ...WINTER, settings: { ...WINTER.settings, lowF: 35 } }
  const page = await mount(call => {
    if (call.method === "PUT") return Response.json(saved)
    if (call.path === "/api/winter-precondition" && hold) {
      const waited = hold
      hold = null
      // Read from the state before the save, answered after it.
      return waited.then(() => Response.json(WINTER))
    }
    return undefined
  })
  try {
    await winterLoaded(page)
    const low = page.container.querySelector<HTMLInputElement>('[aria-label="Heat when below"]')!
    await act(async () => typeInto(page, low, "35"))
    hold = new Promise<void>(resolve => { release = resolve })
    const polls = page.calls.length
    await reactAct(async () => { page.win.document.dispatchEvent(new page.win.Event("visibilitychange")) })
    assert.ok(page.calls.slice(polls).some(c => c.method === "GET" && c.path === "/api/winter-precondition"), "a poll is in flight")
    await act(async () => page.button("Save")!.click())
    assert.equal(page.container.querySelector<HTMLInputElement>('[aria-label="Heat when below"]')!.value, "35")
    release()
    await act(async () => { await new Promise(resolve => setTimeout(resolve, 20)) })
    assert.equal(page.container.querySelector<HTMLInputElement>('[aria-label="Heat when below"]')!.value, "35", "the late poll is dropped")
    assert.equal(page.button("Save")!.disabled, true, "nothing shows as unsaved")
  } finally {
    await page.cleanup()
  }
})

test("the form offers to wake a sleeping car, only on a tap, and keeps what was typed", async () => {
  let woken = false
  const page = await mount(call => {
    if (call.path === "/api/schedules" && !woken) return Response.json({ error: "car asleep", asleep: true }, { status: 502 })
    if (call.path === "/api/schedules?wake=1") woken = true
    return undefined
  })
  try {
    await batteryLoaded(page)
    await act(async () => page.button("Add schedule")!.click())
    await act(async () => inDialog(page).button("Precondition")!.click())
    await act(async () => typeInto(page, inDialog(page).input("Name")!, "Early"))
    assert.match(inDialog(page).dialog.textContent ?? "", /The car is asleep\./)
    assert.equal(page.calls.some(c => c.path.includes("wake=1")), false, "nothing wakes the car by itself")
    await act(async () => inDialog(page).button("Wake the car and load")!.click())
    assert.equal(page.calls.filter(c => c.path.includes("wake=1")).length, 1)
    assert.equal(inDialog(page).input("Name")!.value, "Early")
    assert.equal(inDialog(page).button("Save")!.disabled, false)
  } finally {
    await page.cleanup()
  }
})

test("a change shows on its row while it is sent, and why it failed; the switch waits for the car", async () => {
  let answer: (r: Response) => void = () => {}
  const page = await mount(call => call.method === "POST" && call.path === "/api/schedules/charge"
    ? new Promise<Response>(resolve => { answer = resolve }) : undefined)
  try {
    const toggle = () => page.container.querySelector<HTMLInputElement>('[aria-label="Charge enabled"]')!
    const before = toggle().checked
    await act(async () => toggle().click())
    assert.match(page.container.textContent ?? "", /Sending to the car…/)
    assert.equal(toggle().checked, before)
    await act(async () => answer(Response.json({ ok: false, error: "The car said no." }, { status: 502 })))
    assert.doesNotMatch(page.container.textContent ?? "", /Sending to the car…/)
    const alerts = [...page.container.querySelectorAll('[role="alert"]')]
    assert.equal(alerts.length, 1)
    assert.ok(alerts[0].parentElement?.textContent?.includes("Weekdays"), "on the schedule's own row")
    assert.equal(toggle().checked, before)
  } finally {
    await page.cleanup()
  }
})
