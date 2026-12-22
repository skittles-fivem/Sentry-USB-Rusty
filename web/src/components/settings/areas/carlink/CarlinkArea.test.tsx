import assert from "node:assert/strict"
import { readFileSync } from "node:fs"
import test from "node:test"
import { act, createElement, useState, type ReactNode } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import CarlinkArea from "../../../../pages/settings/areas/CarlinkArea.tsx"
import { rows } from "../../../../pages/settings/areas/carlink.rows.ts"
import { carFromUser, groupFingerprint, parseView } from "./api.ts"
import { droppedRelock, fields, summary } from "./logText.ts"
import { PiLogCard } from "./PiLogCard.tsx"

const SM_FP = "ABCD-EFGH-IJKL-MNOP-QRST-UVWX-YZ23-4567"
const SM2_FP = "BCDE-FGHI-JKLM-NOPQ-RSTU-VWXY-Z234-5672"

function baseView(): Record<string, unknown> {
  return {
    state: "ok", error: null, paired: null, link: null,
    connection: {
      state: "off", detail: null, since_ms: null, retry_in_ms: null, last_status_ms: null, last_req_ms: null,
      last_ping_ms: null, outbox: 0, outbox_dropped: 0,
    },
    clock_synced: true, control_on: false,
    groups: ["charging", "comfort", "security", "access", "alerts", "media", "software", "admin", "schedules"]
      .map((name) => ({ name, on: false })),
    limits: { opening_per_h: null, risky_per_h: null, all_per_min: null },
    car_codes: { required: false, slots: [], max: 16 },
    verbs: ["ping", "cancel", "log-sync", "rotate-key"],
    drops: { count: 0, reasons: {} },
    log: { head_n: 0 },
    vin_configured: true,
    relock_s: 60,
    sentry_hold: null,
    busy: null,
    relock_watches: 0,
  }
}

function pairedView(over: Record<string, unknown> = {}): Record<string, unknown> {
  return {
    ...baseView(),
    paired: {
      car: "c1", vin_h: "0123456789abcdef", sm_kid: "aaaaaaaaaaaaaaaa", sm_fingerprint: SM_FP,
      pi_key: "spk1:AAAA", pi_kid: "bbbbbbbbbbbbbbbb", pi_fingerprint: SM2_FP, vin_matches: true, ble_key: true,
    },
    link: { broker_url: "mqtts://sm.example.com:443", user: "carlink-c1-0123abcd", spki_pin: null },
    connection: { ...(baseView().connection as object), state: "connected", detail: "sm.example.com:443", since_ms: 1 },
    ...over,
  }
}

interface Sent { method: string; url: string; body: unknown }
type Answer = { status?: number; body: unknown }

interface Dom {
  win: Window
  container: HTMLElement
  sent: Sent[]
  text: () => string
  settle: () => Promise<void>
  type: (label: string, value: string) => Promise<void>
  input: (label: string) => HTMLInputElement
  button: (text: string) => HTMLButtonElement
  click: (element: { click: () => void }) => Promise<void>
  press: (from: string, target: HTMLInputElement | HTMLButtonElement, whileDown?: () => void) => Promise<void>
}

async function render(
  routes: (method: string, url: string, body: unknown) => Answer | Promise<Answer>, run: (dom: Dom) => Promise<void>, area = CarlinkArea as () => ReactNode,
) {
  const win = new Window({ url: "http://localhost/settings?area=sentry-mate-control" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, Element: win.Element, HTMLElement: win.HTMLElement,
    IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const sent: Sent[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    const method = init?.method ?? "GET"
    const body = init?.body ? JSON.parse(String(init.body)) : undefined
    if (method !== "GET") {
      assert.equal((init?.headers as Record<string, string>)["Content-Type"], "application/json", "changes are sent as JSON")
    }
    sent.push({ method, url, body })
    // As a browser does it: the call ends when its signal says so.
    const aborted = new Promise<never>((_, reject) => {
      init?.signal?.addEventListener("abort", () => reject(init.signal!.reason as Error))
    })
    const answer = await Promise.race([routes(method, url, body), aborted])
    return Response.json(answer.body, { status: answer.status ?? 200 })
  }
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)) })
  const input = (label: string) => {
    const found = container.querySelector(`input[aria-label="${label}"]`) as unknown as HTMLInputElement | null
    assert.ok(found, `input ${label}`)
    return found
  }
  const dom: Dom = {
    win, container, sent,
    text: () => win.document.body.textContent ?? "",
    settle,
    input,
    type: async (label, value) => {
      const field = input(label)
      await act(async () => {
        field.focus()
        Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value")!.set!.call(field, value)
        field.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event)
      })
      await settle()
    },
    button: (text) => {
      const found = [...win.document.querySelectorAll("button")].find((button) => button.textContent === text)
      assert.ok(found, `button ${text}`)
      return found as unknown as HTMLButtonElement
    },
    click: async (element) => {
      await act(async () => element.click())
      await settle()
    },
    // A mouse press while the box `from` has the focus, as a browser does it:
    // the press blurs the box, the page draws, then the button comes up. A
    // control that is disabled by then gets no click.
    press: async (from, target, whileDown) => {
      const fire = (type: string) => act(async () => {
        target.dispatchEvent(new win.Event(type, { bubbles: true, cancelable: true }) as unknown as Event)
      })
      assert.equal(win.document.activeElement, input(from) as unknown, `${from} has the focus`)
      await fire("pointerdown")
      await fire("mousedown")
      await act(async () => input(from).blur())
      await settle()
      whileDown?.()
      await fire("pointerup")
      await fire("mouseup")
      if (!target.disabled && win.document.contains(target as never)) await act(async () => target.click())
      await settle()
    },
  }
  try {
    await act(async () => root.render(createElement(MemoryRouter, {}, createElement(area))))
    await settle()
    await settle()
    await run(dom)
  } finally {
    await act(async () => root.unmount())
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor)
      else Reflect.deleteProperty(globalThis, key)
    }
    win.close()
  }
}

const emptyLog = { head_n: 0, entries: [], more: false }

/** The spec's B.6 statement and B.7 line, as plain text. */
function specText(): { trust: string; kill: string } {
  const spec = readFileSync(new URL("../../../../../../docs/spec/car-control.md", import.meta.url), "utf8")
  const section = spec.slice(spec.indexOf("### B.6"), spec.indexOf("### B.7"))
  const quoted = section.slice(section.indexOf("\"By default") + 1, section.lastIndexOf("not a lock.\"") + "not a lock.".length)
  const trust = quoted.replace(/\*\*/g, "").replace(/^- /gm, "").replace(/\s+/g, " ").trim()
  const b7 = spec.slice(spec.indexOf("### B.7"))
  const kill = /"(To cut off the Pi completely:[^"]+)"/.exec(b7)![1]
  return { trust, kill }
}

test("helpers: the car slug from a carlink login, fingerprints in 8 groups of 4, and a strict View", () => {
  assert.equal(carFromUser("carlink-c12-0a1b2c3d"), "c12")
  assert.equal(carFromUser("carlink-c0-0a1b2c3d"), null)
  assert.equal(carFromUser("someone"), null)
  assert.equal(groupFingerprint("ABCDEFGHIJKLMNOPQRSTUVWXYZ234567"), SM_FP)
  assert.equal(groupFingerprint(SM_FP), SM_FP)
  assert.equal(parseView(pairedView()).paired?.car, "c1")
  assert.throws(() => parseView({ ...baseView(), control_on: "no" }))
  assert.throws(() => parseView({ ...baseView(), groups: [{ name: "basic", on: true }] }))
  const limits = { opening_per_h: 0, risky_per_h: 100, all_per_min: 1 }
  assert.deepEqual(parseView({ ...baseView(), limits }).limits, limits)
  for (const bad of [{ opening_per_h: 101 }, { risky_per_h: 1.5 }, { all_per_min: 0 }, { all_per_min: "5" }, { risky_per_h: undefined }]) {
    assert.throws(() => parseView({ ...baseView(), limits: { ...limits, ...bad } }), JSON.stringify(bad))
  }
  assert.throws(() => parseView({ ...baseView(), limits: undefined }))
  assert.throws(() => parseView({ ...baseView(), relock_s: 29 }))
  assert.throws(() => parseView({ ...baseView(), relock_s: 301 }))
  assert.throws(() => parseView({ ...baseView(), sentry_hold: { since_ms: "x" } }))
  assert.equal(parseView({ ...baseView(), sentry_hold: { since_ms: 5 } }).sentry_hold?.since_ms, 5)
  const ids = new Set(rows.map((row) => row.id))
  assert.equal(ids.size, rows.length, "row ids are unique")
})

test("without a web login the page only says to set one", async () => render(
  () => ({ status: 403, body: { error: "Set a web login first", code: "login_required" } }),
  async ({ text, container }) => {
    assert.match(text(), /Set a web login first \(Security & Privacy\)\. Sentry Mate control can only be set up by someone signed in to this Sentry USB\./)
    assert.doesNotMatch(text(), /Accept commands from Sentry Mate/)
    assert.doesNotMatch(text(), /By default, car commands/)
    assert.equal(container.querySelector("a")?.getAttribute("href"), "/settings?area=security&row=WEB_USERNAME")
  },
))

test("pairing: the trust statement word for word, the fingerprint, and Save only once the box is ticked", async () => {
  let view = baseView()
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/pair/preview") {
      const key = (body as { sm_key: string }).sm_key
      if (key.startsWith("spk1:")) return { status: 400, body: { error: "This is the Pi's key; paste the Sentry Mate key here", code: "bad_request" } }
      return { body: { fingerprint: key === "smk1:one" ? SM_FP : SM2_FP, kid: "aaaaaaaaaaaaaaaa", vin_h: "0123456789abcdef" } }
    }
    if (url === "/api/carlink/pair" && method === "POST") {
      view = pairedView()
      return { body: view }
    }
    return { status: 404, body: { error: "no", code: "not_found" } }
  }, async (dom) => {
    const { trust, kill } = specText()
    const blocks = [...dom.container.querySelectorAll("[data-trust-statement] p, [data-trust-statement] li")]
    const shown = blocks.map((block) => block.textContent).join(" ").replace(/\s+/g, " ").trim()
    assert.equal(shown, trust, "B.6 is shown whole and word for word")
    assert.equal(dom.container.querySelector("[data-kill-switch]")!.textContent, kill)
    assert.doesNotMatch(dom.text(), /later update/, "this build runs car commands")
    assert.match(dom.text(), /This update runs car commands from Sentry Mate\. They come in 9 groups: Charging, Comfort, Security, Access, Alerts, Media, Software, Admin and Schedules\./)
    assert.match(dom.text(), /Each group stays off until you turn it on under Control\./)
    assert.match(dom.text(), /No car command runs while the main Control switch is off\./)
    assert.match(dom.text(), /Every command from Sentry Mate, except Wake, runs only while the car is in Park\./)
    assert.match(dom.text(), /The Pi may still re-lock the car, or stop heating it started, in any gear\./)
    assert.match(dom.text(), /Not in this update yet: adding a key or a temporary key, and the car's older scheduled charging and scheduled departure\./)
    assert.doesNotMatch(dom.text(), /Accept commands from Sentry Mate/, "no control switches while unpaired")
    assert.match(dom.text(), /Sentry Mate's web port/)

    await dom.type("Broker URL", "mqtts://sm.example.com:443")
    await dom.type("User name", "carlink-c7-0a1b2c3d")
    assert.equal(dom.input("Car").value, "c7", "the car is filled in from the login name")
    await dom.type("Password", "pw-secret")
    const save = dom.button("Save")
    assert.equal(save.disabled, true)

    await dom.type("Sentry Mate key", "spk1:pi")
    assert.match(dom.text(), /This is the Pi's key; paste the Sentry Mate key here/)
    await dom.type("Sentry Mate key", "smk1:one")
    assert.match(dom.text(), new RegExp(SM_FP))
    assert.match(dom.text(), /0123456789abcdef · must match Sentry Mate/)
    assert.equal(dom.button("Save").disabled, true, "no Save until the fingerprint box is ticked")
    const tick = () => [...dom.container.querySelectorAll("label")]
      .find((label) => label.textContent === "This matches the fingerprint Sentry Mate shows")!.querySelector("input") as unknown as HTMLInputElement
    await dom.click(tick())
    assert.equal(dom.button("Save").disabled, false)

    // A different key hides the old fingerprint and clears the tick.
    await dom.type("Sentry Mate key", "smk1:two")
    assert.match(dom.text(), new RegExp(SM2_FP))
    assert.equal(tick().checked, false)
    assert.equal(dom.button("Save").disabled, true)
    await dom.click(tick())
    await dom.click(dom.button("Save"))
    const pair = dom.sent.find((call) => call.url === "/api/carlink/pair")!
    assert.deepEqual(pair.body, {
      broker_url: "mqtts://sm.example.com:443", user: "carlink-c7-0a1b2c3d", pass: "pw-secret", car: "c7",
      sm_key: "smk1:two", fingerprint: SM2_FP, confirm: true,
    })
    assert.match(dom.text(), /spk1:AAAA/, "the Pi key is shown once paired")
    assert.match(dom.text(), /Paste this into Sentry Mate's pairing dialog/)
    assert.match(dom.text(), /Connected to sm\.example\.com:443/)
  })
})

test("an empty certificate pin warns and never blocks Save; no warning where no pin applies", async () => {
  const base = pairedView()
  const link = { broker_url: "mqtts://sm.example.com:443", user: "carlink-c1-0123abcd", spki_pin: null as string | null }
  const view = pairedView({ link, connection: { ...(base.connection as object), state: "error", detail: "certificate not trusted" } })
  let current: unknown = pairedView({ paired: null, link: null })
  const warning = /No certificate pin/
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: current }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/pair/preview") return { body: { fingerprint: SM_FP, kid: "cccccccccccccccc", vin_h: null } }
    if (url === "/api/carlink/pair") { current = view; return { body: view } }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /Needed unless your Sentry Mate has a publicly trusted certificate/)
    await dom.type("Broker URL", "mqtts://sm.example.com:443")
    await dom.type("User name", "carlink-c1-0123abcd")
    await dom.type("Password", "pw")
    assert.doesNotMatch(dom.text(), warning, "not before the form is filled in")
    await dom.type("Sentry Mate key", "smk1:one")
    assert.match(dom.text(), warning)
    await dom.type("Certificate pin", "ab".repeat(32))
    assert.doesNotMatch(dom.text(), warning)
    await dom.type("Certificate pin", "")
    assert.match(dom.text(), warning)
    await dom.type("Broker URL", "mqtt://sm.example.com:443")
    assert.doesNotMatch(dom.text(), warning, "a pin does not apply to mqtt://")
    await dom.type("Broker URL", "mqtts://sm.example.com:443")
    await dom.click([...dom.container.querySelectorAll("label")]
      .find((label) => label.textContent === "This matches the fingerprint Sentry Mate shows")!.querySelector("input") as unknown as HTMLInputElement)
    assert.equal(dom.button("Save").disabled, false, "warned, not blocked")
    await dom.click(dom.button("Save"))
    assert.equal(dom.sent.filter((call) => call.url === "/api/carlink/pair").length, 1)
    assert.match(dom.text(), /spk1:AAAA/)
    assert.match(dom.text(), warning, "still said after saving while it cannot connect")
    // The form where the pin can be added to this link says it too.
    await dom.click(dom.button("Change broker password"))
    assert.match(dom.text(), warning)
    await dom.type("New certificate pin", "ab".repeat(32))
    assert.doesNotMatch(dom.text(), warning)
  })
})

test("changing the link warns about an empty pin unless the saved link works without one", async () => {
  const link = { broker_url: "mqtts://sm.example.com:443", user: "carlink-c1-0123abcd", spki_pin: null as string | null }
  const warning = /No certificate pin/
  for (const [state, warned] of [["connected", false], ["off", false], ["connecting", true], ["error", true]] as const) {
    const base = pairedView()
    const view = pairedView({ link, connection: { ...(base.connection as object), state } })
    await render((method, url) => {
      if (url === "/api/carlink" && method === "GET") return { body: view }
      if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
      return { status: 404, body: {} }
    }, async (dom) => {
      await dom.click(dom.button("Change broker password"))
      assert.equal(warning.test(dom.text()), warned, state)
      await dom.type("New broker URL", "mqtts://other.example.net:443")
      assert.match(dom.text(), warning, state)
      await dom.type("New broker URL", "mqtt://other.example.net:443")
      assert.doesNotMatch(dom.text(), warning, state)
    })
  }
})

test("pairing again needs the second box, Replace the Sentry Mate this Pi trusts", async () => {
  const view = pairedView()
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/pair/preview") return { body: { fingerprint: SM2_FP, kid: "cccccccccccccccc", vin_h: null } }
    if (url === "/api/carlink/pair") return { body: view }
    return { status: 404, body: {} }
  }, async (dom) => {
    await dom.click(dom.button("Pair again"))
    assert.match(dom.text(), /The Sentry Mate this Pi trusts now/)
    assert.match(dom.text(), new RegExp(SM_FP))
    await dom.type("Broker URL", "mqtts://sm.example.com:443")
    await dom.type("User name", "carlink-c1-0123abcd")
    await dom.type("Password", "pw")
    await dom.type("Sentry Mate key", "smk1:new")
    const box = (text: string) => [...dom.container.querySelectorAll("label")]
      .find((label) => label.textContent === text)!.querySelector("input") as unknown as HTMLInputElement
    await dom.click(box("This matches the fingerprint Sentry Mate shows"))
    assert.equal(dom.button("Save").disabled, true, "the replace box is required too")
    await dom.click(box("Replace the Sentry Mate this Pi trusts"))
    assert.equal(dom.button("Save").disabled, false)
    await dom.click(dom.button("Save"))
    const pair = dom.sent.find((call) => call.url === "/api/carlink/pair")!
    assert.equal((pair.body as Record<string, unknown>).replace_fingerprint, SM_FP)
    assert.equal((pair.body as Record<string, unknown>).replace_confirm, true)
  })
})

test("group switches stay off and disabled while the master switch is off", async () => {
  let view = pairedView()
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/settings") {
      const b = body as { master_on?: boolean }
      if (b.master_on !== undefined) view = { ...view, control_on: b.master_on }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    const master = dom.input("Accept commands from Sentry Mate")
    assert.equal(master.checked, false, "off by default")
    for (const name of ["Charging", "Comfort", "Security", "Access", "Alerts", "Media", "Software", "Admin", "Schedules"]) {
      const group = dom.input(name)
      assert.equal(group.checked, false, `${name} off`)
      assert.equal(group.disabled, true, `${name} disabled while the master is off`)
    }
    assert.match(dom.text(), /Charge port, charging start and stop, charge limit and current/)
    assert.match(dom.text(), /The allow list is a policy, not a lock: the Pi's key in the car is a full key\./)
    await dom.click(master)
    assert.deepEqual(dom.sent.find((call) => call.url === "/api/carlink/settings")?.body, { master_on: true })
    assert.equal(dom.input("Charging").disabled, false)
    // The car-code switch waits for a person.
    const cc = dom.input("Require a car code for risky commands")
    assert.equal(cc.disabled, true)
    assert.match(dom.text(), /Add a person first/)
  })
})

test("car codes: the QR as an image and the secret shown once, a 6-digit code to finish, the last slot kept while required", async () => {
  let view = baseView()
  const svg = "<svg xmlns=\"http://www.w3.org/2000/svg\"><path d=\"M0,0h1v1h-1z\"/></svg>"
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/car-codes") {
      return { body: { token: "t1", slot: "cc-1a2b3c4d", uri: "otpauth://totp/x?secret=JBSWY3DPEHPK3PXP", secret: "JBSWY3DPEHPK3PXP", qr_svg: svg } }
    }
    if (url === "/api/carlink/car-codes/finish") {
      assert.deepEqual(body, { token: "t1", code: "123456" })
      view = { ...view, car_codes: { required: true, slots: [{ id: "cc-1a2b3c4d", label: "Anna", locked_until_ms: null }], max: 16 } }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /Car code \(per car, the switch on the Pi\) is off: this server, or anyone who takes it over/)
    await dom.click(dom.button("Add person"))
    const name = [...dom.win.document.querySelectorAll("label")]
      .find((label) => label.textContent?.startsWith("Name (kept on this Pi only)"))!.querySelector("input") as unknown as HTMLInputElement
    await act(async () => {
      Object.getOwnPropertyDescriptor(dom.win.HTMLInputElement.prototype, "value")!.set!.call(name, "Anna")
      name.dispatchEvent(new dom.win.Event("input", { bubbles: true }) as unknown as Event)
    })
    await dom.click(dom.button("Next"))
    const img = dom.win.document.querySelector('img[alt="Car code QR"]')!
    assert.equal(img.getAttribute("src"), `data:image/svg+xml;base64,${btoa(svg)}`)
    assert.equal(dom.win.document.querySelector("svg path[d='M0,0h1v1h-1z']"), null, "never drawn as inner HTML")
    assert.match(dom.text(), /JBSWY3DPEHPK3PXP/)
    assert.equal(dom.button("Finish").disabled, true)
    const code = dom.win.document.querySelector('input[aria-label="Code from the app"]') as unknown as HTMLInputElement
    await act(async () => {
      Object.getOwnPropertyDescriptor(dom.win.HTMLInputElement.prototype, "value")!.set!.call(code, "123456")
      code.dispatchEvent(new dom.win.Event("input", { bubbles: true }) as unknown as Event)
    })
    await dom.click(dom.button("Finish"))
    assert.doesNotMatch(dom.text(), /JBSWY3DPEHPK3PXP/, "the secret is gone once the dialog closes")
    assert.match(dom.text(), /cc-1a2b3c4d · give this id to Sentry Mate's admin/)
    assert.equal(dom.button("Remove").disabled, true)
    assert.match(dom.text(), /Turn off Require a car code first/)
  })
})

test("the replace box belongs to the fingerprint it was ticked for: a rotation while the form is open clears it", async () => {
  let view = pairedView()
  let poll: (() => void) | null = null
  const realSetInterval = globalThis.setInterval
  globalThis.setInterval = ((fn: () => void) => { poll = fn; return 0 }) as unknown as typeof setInterval
  try {
    await render((method, url) => {
      if (url === "/api/carlink" && method === "GET") return { body: view }
      if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
      if (url === "/api/carlink/pair/preview") return { body: { fingerprint: SM2_FP, kid: "cccccccccccccccc", vin_h: null } }
      return { status: 404, body: {} }
    }, async (dom) => {
      await dom.click(dom.button("Pair again"))
      await dom.type("Broker URL", "mqtts://sm.example.com:443")
      await dom.type("User name", "carlink-c1-0123abcd")
      await dom.type("Password", "pw")
      await dom.type("Sentry Mate key", "smk1:new")
      const box = (text: string) => [...dom.container.querySelectorAll("label")]
        .find((label) => label.textContent === text)!.querySelector("input") as unknown as HTMLInputElement
      await dom.click(box("This matches the fingerprint Sentry Mate shows"))
      await dom.click(box("Replace the Sentry Mate this Pi trusts"))
      assert.equal(dom.button("Save").disabled, false)
      // Sentry Mate rotated its key meanwhile: the page shows the new one, unticked.
      const rotated = "CDEF-GHIJ-KLMN-OPQR-STUV-WXYZ-2345-6723"
      view = pairedView({ paired: { ...(pairedView().paired as object), sm_fingerprint: rotated } })
      assert.ok(poll, "the page polls")
      await act(async () => poll!())
      await dom.settle()
      assert.match(dom.text(), new RegExp(rotated))
      assert.equal(box("Replace the Sentry Mate this Pi trusts").checked, false)
      assert.equal(dom.button("Save").disabled, true, "a tick for another fingerprint does not count")
    })
  } finally {
    globalThis.setInterval = realSetInterval
  }
})

test("a group left on can be turned off while the master switch is off; Unpair says what it turns off", async () => {
  let view = pairedView({
    groups: (pairedView().groups as { name: string; on: boolean }[]).map((g) => ({ ...g, on: g.name === "access" })),
  })
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/settings") {
      const b = body as { groups?: Record<string, boolean> }
      view = { ...view, groups: (view.groups as { name: string; on: boolean }[]).map((g) => ({ ...g, on: b.groups?.[g.name] ?? g.on })) }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    const access = dom.input("Access")
    assert.equal(access.checked, true)
    assert.equal(access.disabled, false, "on: can be turned off with the master off")
    assert.equal(dom.input("Media").disabled, true, "off: turning on waits for the master")
    await dom.click(access)
    assert.deepEqual(dom.sent.find((call) => call.url === "/api/carlink/settings")?.body, { groups: { access: false } })
    assert.equal(dom.input("Access").checked, false)
    await dom.click(dom.button("Unpair"))
    assert.match(dom.text(), /turns the master switch and every group off/)
  })
})

test("a state that cannot be opened offers a confirmed local reset", async () => {
  let view: Record<string, unknown> = { ...baseView(), state: "failed", error: "Could not open the car-control state: pairing.json is damaged" }
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/reset") {
      assert.deepEqual(body, { confirm: true })
      view = baseView()
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /pairing\.json is damaged/)
    await dom.click(dom.button("Reset Sentry Mate control"))
    assert.equal(dom.sent.filter((call) => call.url === "/api/carlink/reset").length, 0, "nothing before the confirm")
    await dom.click(dom.button("Reset"))
    assert.equal(dom.sent.filter((call) => call.url === "/api/carlink/reset").length, 1)
    assert.doesNotMatch(dom.text(), /Reset Sentry Mate control/)
    assert.match(dom.text(), /Broker URL/, "the pairing form is back")
  })
})

test("an unsynced clock says why commands are refused", async () => {
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: pairedView({ clock_synced: false }) }
    if (url === "/api/system/time-sync") return { body: { synced: false, setting: "", problem: "no_answer", show_warning: true } }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /Every command is refused until NTP has synced the Pi's clock/)
    assert.match(dom.text(), /after the clock was set/)
    assert.match(dom.text(), /Time server not reachable \(UDP port 123 may be blocked by your router\)\. Set one under Time server/)
  })
})

test("an unsynced clock kept by another time service names that service's file, not the setting that is off", async () => {
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: pairedView({ clock_synced: false }) }
    if (url === "/api/system/time-sync") {
      return { body: { synced: false, setting: "", setting_used: false, service: "ntpsec", service_file: "/etc/ntpsec/ntp.conf", problem: "no_answer", show_warning: true } }
    }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /Allow outbound UDP port 123 in your router, or set a time server that answers in \/etc\/ntpsec\/ntp\.conf/)
    assert.doesNotMatch(dom.text(), /Set one under Time server/)
  })
})

test("an unsynced clock without a time service says so, not that it clears by itself", async () => {
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: pairedView({ clock_synced: false }) }
    if (url === "/api/system/time-sync") {
      return { body: { synced: false, setting: "", setting_used: true, service: null, problem: "no_service", show_warning: true } }
    }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /No time service is running on this Pi\. Restart the Pi/)
    assert.doesNotMatch(dom.text(), /clears once NTP/)
    assert.doesNotMatch(dom.text(), /Set one under Time server/)
  })
})

test("relock seconds are saved in range, and the Sentry hold can be released", async () => {
  let view = pairedView({ control_on: true, sentry_hold: { since_ms: 1_765_390_000_000 } })
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/settings") {
      const b = body as { relock_s?: number }
      if (b.relock_s !== undefined) view = { ...view, relock_s: b.relock_s }
      return { body: view }
    }
    if (url === "/api/carlink/sentry-hold/release" && method === "POST") {
      view = { ...view, sentry_hold: null }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.equal(dom.input("Relock seconds").value, "60")
    await dom.type("Relock seconds", "20")
    await act(async () => { dom.input("Relock seconds").dispatchEvent(new dom.win.Event("focusout", { bubbles: true }) as unknown as Event) })
    await dom.settle()
    assert.equal(dom.sent.filter((call) => call.url === "/api/carlink/settings").length, 0, "20 s is not sent")
    await dom.type("Relock seconds", "90")
    await act(async () => { dom.input("Relock seconds").dispatchEvent(new dom.win.Event("focusout", { bubbles: true }) as unknown as Event) })
    await dom.settle()
    assert.deepEqual(dom.sent.find((call) => call.url === "/api/carlink/settings")?.body, { relock_s: 90 })
    assert.match(dom.text(), /Sentry Mate turned Sentry Mode off/)
    assert.match(dom.text(), /comes back on at the next keep-awake start, not during one already running/)
    await dom.click(dom.button("Release the Sentry hold"))
    assert.deepEqual(dom.sent.find((call) => call.url === "/api/carlink/sentry-hold/release")?.body, { confirm: true })
    assert.match(dom.text(), /None\. A Sentry Mode off from Sentry Mate/)
  })
})

test("limits: none until a number is typed, checked before it is sent, and taken away again", async () => {
  let view = pairedView({ control_on: true })
  let refuse = false
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/settings") {
      if (refuse) return { status: 400, body: { error: "The Pi said no", code: "bad_request" } }
      view = { ...view, limits: { ...(view.limits as object), ...(body as { limits: object }).limits } }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    const puts = () => dom.sent.filter((call) => call.url === "/api/carlink/settings").map((call) => call.body)
    const choose = async (label: string, text: string) => {
      const found = [...dom.container.querySelectorAll(`div[aria-label="${label}"] button`)].find((b) => b.textContent === text)
      assert.ok(found, `${label}: ${text}`)
      await dom.click(found as unknown as HTMLButtonElement)
    }
    const pressed = (label: string) => dom.container.querySelector(`div[aria-label="${label}"] button[aria-pressed="true"]`)?.textContent
    const leave = async (label: string) => {
      await act(async () => { dom.input(label).dispatchEvent(new dom.win.Event("focusout", { bubbles: true }) as unknown as Event) })
      await dom.settle()
    }
    const names = ["Opening commands per hour", "Risky commands per hour", "All commands per minute"]
    for (const name of names) {
      const buttons = [...dom.container.querySelectorAll(`div[aria-label="${name}"] button`)].map((b) => b.textContent)
      assert.deepEqual(buttons, ["No limit", "Limit"], name)
      assert.equal(pressed(name), "No limit", name)
      assert.equal(dom.container.querySelector(`input[aria-label="${name}, limit"]`), null, name)
    }
    // "Limit" alone saves nothing; a bad number is not sent.
    const all = "All commands per minute, limit"
    await choose(names[2], "Limit")
    assert.match(dom.text(), /Type a number from 1 to 100\./)
    await leave(all)
    for (const bad of ["0", "101", "1.5", "-1", "x"]) {
      await dom.type(all, bad)
      await leave(all)
    }
    assert.deepEqual(puts(), [])
    await dom.type(all, "20")
    await leave(all)
    assert.deepEqual(puts(), [{ limits: { all_per_min: 20 } }])
    assert.equal(pressed(names[2]), "Limit")
    // 0 is allowed for the other two, and is not "No limit".
    await choose(names[0], "Limit")
    await dom.type(`${names[0]}, limit`, "0")
    await leave(`${names[0]}, limit`)
    assert.deepEqual(puts().at(-1), { limits: { opening_per_h: 0 } })
    assert.equal(pressed(names[0]), "Limit")
    assert.equal(dom.input(`${names[0]}, limit`).value, "0")
    await choose(names[0], "No limit")
    assert.deepEqual(puts().at(-1), { limits: { opening_per_h: null } })
    assert.equal(pressed(names[0]), "No limit")
    const press = new dom.win.Event("mousedown", { bubbles: true, cancelable: true })
    await act(async () => { dom.container.querySelector(`div[aria-label="${names[2]}"] button`)!.dispatchEvent(press as unknown as Event) })
    assert.equal(press.defaultPrevented, true, "a press on the choice does not take the focus and save the typed number")
    refuse = true
    await choose(names[2], "No limit")
    assert.match(dom.text(), /The Pi said no/)
    assert.equal(pressed(names[2]), "Limit", "still set")
  })
})

test("Pi log: an entry in plain words, the result before anything else", () => {
  const line = (o: Record<string, unknown>) => JSON.stringify(o)
  assert.deepEqual(summary(line({ kind: "cmd", id: "01J", verb: "climate-on", actor: "Sam", seq: 1, status: "done", code: "ok" })), { text: "Climate on: done, asked by Sam", failed: false })
  assert.deepEqual(summary(line({ kind: "cmd", id: "01J", verb: "trunk-open", seq: 1, status: "refused", code: "not_in_park" })), { text: "Open trunk: failed: not in Park", failed: true })
  assert.equal(summary(line({ kind: "cmd", verb: "new-thing", status: "failed", code: "odd_code" }))?.text, "New thing: failed: odd_code", "an unknown verb or code is not hidden")
  assert.equal(summary(line({ kind: "sched", ver: 4, origin: "sm", items_changed: ["ch-1", "ch-2"] }))?.text, "Schedules changed in Sentry Mate (2 items)")
  assert.equal(summary(line({ kind: "boot", version: "v3.1" }))?.text, "Pi started, version v3.1")
  assert.equal(summary(line({ kind: "dropped", count: 5, reasons: { rate_limited: 5 } }))?.text, "5 messages ignored: too many commands")
  assert.equal(summary(line({ kind: "brand_new", a: 1 })), null)
  assert.equal(summary("not json"), null)
})

test("Pi log: a dropped relock in red with its reason, the v1.2 words, never a raw null", async () => {
  const line = (o: Record<string, unknown>) => JSON.stringify({ n: 1, prev: "0".repeat(64), at_ms: 1, ...o })
  const dropped = line({ kind: "relock", id: "01J", why: "no_door", status: "failed", code: "internal", attempts: 0, dropped: "master_off" })
  assert.equal(droppedRelock(dropped), "Auto-relock dropped; the car may be unlocked (car control was turned off)")
  assert.equal(droppedRelock(line({ kind: "relock", dropped: "unpaired" })), "Auto-relock dropped; the car may be unlocked (the Pi was unpaired)")
  assert.match(droppedRelock(line({ kind: "relock", dropped: "restart" }))!, /the Pi restarted/)
  assert.equal(droppedRelock(line({ kind: "relock", status: "done", code: "ok", attempts: 1 })), null)
  assert.equal(droppedRelock(line({ kind: "pair", dropped: "x" })), null)
  assert.equal(fields(dropped), "id 01J · why no_door · status failed · code internal · 0 lock tries")
  assert.equal(fields(line({ kind: "kill", what: "unpaired", ids: ["01J"], more: 0 })), "unpaired · ids [\"01J\"]")
  assert.equal(fields(line({ kind: "kill", what: "master_off", ids: [], more: 3 })), "car control turned off · ids [] · and 3 more")
  assert.equal(fields(line({ kind: "pair", what: "reset", pi_kid: "k1", sm_kid: null })), "local reset · pi_kid k1")
  assert.doesNotMatch(fields(line({ kind: "cmd", msg: null, code: "ok" })), /null/)

  const page = { head_n: 2, more: false, entries: [
    { n: 2, at_ms: 1_765_390_000_000, kind: "relock", line: dropped },
    { n: 1, at_ms: 1_765_390_000_000, kind: "pair", line: line({ kind: "pair", what: "reset" }) },
  ] }
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: pairedView({ log: { head_n: 2 } }) }
    if (url.startsWith("/api/carlink/log")) return { body: page }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /Auto-relock dropped; the car may be unlocked \(car control was turned off\)/)
    assert.match(dom.text(), /local reset/)
  })
})

test("master off and unpair warn that a running auto-relock is dropped", async () => {
  let view = pairedView({ control_on: true, relock_watches: 1 })
  await render((method, url, body) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/settings") {
      const b = body as { master_on?: boolean }
      if (b.master_on !== undefined) view = { ...view, control_on: b.master_on, relock_watches: 0 }
      return { body: view }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    await dom.click(dom.button("Unpair"))
    assert.match(dom.text(), /An auto-relock is running: unpairing drops it and the car may stay unlocked/)
    await dom.click(dom.button("Cancel"))
    await dom.click(dom.input("Accept commands from Sentry Mate"))
    assert.equal(dom.sent.filter((call) => call.url === "/api/carlink/settings").length, 0, "nothing before the confirm")
    assert.match(dom.text(), /Turning control off drops it, and the car may stay unlocked/)
    await dom.click(dom.button("Turn off"))
    assert.deepEqual(dom.sent.find((call) => call.url === "/api/carlink/settings")?.body, { master_on: false })
  })
})

test("pairing: a repeat pairing warns that car codes are wiped, a slug mismatch blocks Save, the VIN mismatch text", async () => {
  const view = pairedView({ control_on: true, paired: { ...(pairedView().paired as object), vin_matches: false } })
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (url === "/api/carlink/pair/preview") return { body: { fingerprint: SM2_FP, kid: "cccccccccccccccc", vin_h: null } }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /The Pi's car key is for a different car; pair again/)
    assert.match(dom.text(), /Control is off/)
    await dom.click(dom.button("Pair again"))
    assert.match(dom.text(), /every car code \(and the car-code switch\)/)
    assert.match(dom.text(), /a running auto-relock is dropped/)
    await dom.type("Broker URL", "mqtts://sm.example.com:443")
    await dom.type("User name", "carlink-c1-0123abcd")
    await dom.type("Password", "pw")
    await dom.type("Car", "c2")
    await dom.type("Certificate pin", "AB:cd ".repeat(16))
    await dom.type("Sentry Mate key", "smk1:new")
    const box = (text: string) => [...dom.container.querySelectorAll("label")]
      .find((label) => label.textContent === text)!.querySelector("input") as unknown as HTMLInputElement
    await dom.click(box("This matches the fingerprint Sentry Mate shows"))
    await dom.click(box("Replace the Sentry Mate this Pi trusts"))
    assert.match(dom.text(), /The car does not match the user name/)
    assert.equal(dom.button("Save").disabled, true)
    await dom.type("Car", "c1")
    assert.doesNotMatch(dom.text(), /The car does not match the user name/)
    assert.equal(dom.button("Save").disabled, false, "any pin format is left to the Pi")
  })
})

test("no BLE car key: the page says control is off with the no-key text, never 'a different car'", async () => {
  const view = pairedView({ control_on: true, paired: { ...(pairedView().paired as object), vin_matches: false, ble_key: false } })
  await render((method, url) => {
    if (url === "/api/carlink" && method === "GET") return { body: view }
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    return { status: 404, body: {} }
  }, async (dom) => {
    assert.match(dom.text(), /The Pi has no BLE car key; set one up for this car/)
    assert.match(dom.text(), /Control is off/)
    assert.doesNotMatch(dom.text(), /for a different car/)
  })
})

/**
 * A Pi whose answers to a change wait for `answer()`; it applies a change when
 * it answers it, so the order of the answers is the order in which they came.
 * It keeps a settings revision as the real one does.
 */
function slowPi(first: Record<string, unknown>) {
  const pi = { view: { ...first, settings_rev: "a-0" } as Record<string, unknown>, refuse: false }
  const held: (() => void)[] = []
  let n = 0
  const move = () => { pi.view = { ...pi.view, settings_rev: `a-${++n}` } }
  const isStale = (url: string, body: unknown) => {
    const b = body as { master_on?: boolean; groups?: Record<string, boolean>; relock_s?: number; limits?: object; settings_rev?: string }
    const onlyOff = !b.master_on && !Object.values(b.groups ?? {}).includes(true) && b.relock_s === undefined && !b.limits
    return url.endsWith("/settings") && !onlyOff && b.settings_rev !== pi.view.settings_rev
  }
  const apply = (url: string, body: unknown) => {
    const b = body as { master_on?: boolean; groups?: Record<string, boolean>; relock_s?: number; limits?: object; on?: boolean }
    const v = pi.view
    if (url.endsWith("/release")) return { ...v, sentry_hold: null }
    if (url.endsWith("/required")) return { ...v, car_codes: { ...(v.car_codes as object), required: b.on } }
    return {
      ...v, control_on: b.master_on ?? v.control_on, relock_s: b.relock_s ?? v.relock_s,
      limits: { ...(v.limits as object), ...b.limits },
      groups: (v.groups as { name: string; on: boolean }[]).map((g) => ({ ...g, on: b.groups?.[g.name] ?? g.on })),
    }
  }
  const routes = (method: string, url: string, body: unknown): Answer | Promise<Answer> => {
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    if (method === "GET") return { body: pi.view }
    return new Promise((resolve) => held.push(() => {
      if (pi.refuse) return resolve({ status: 400, body: { error: "The Pi said no", code: "bad_request" } })
      if (isStale(url, body)) return resolve({ status: 409, body: { error: STALE, code: "stale" } })
      const was = pi.view.settings_rev
      pi.view = apply(url, body)
      if (!url.endsWith("/settings")) return resolve({ body: pi.view })
      move()
      resolve({ body: { ...pi.view, settings_rev_was: was } })
    }))
  }
  const answer = async (dom: Dom, onTheirWay = 1, which = 0) => {
    assert.equal(held.length, onTheirWay, "one change at a time is on its way; only master off does not wait")
    held.splice(which, 1)[0]()
    await dom.settle()
  }
  const changes = (dom: Dom) => dom.sent.filter((call) => call.method !== "GET").map((call) => {
    const { settings_rev: _, ...body } = call.body as Record<string, unknown>
    return body
  })
  /** Another page's change. */
  const other = (change: Record<string, unknown>) => {
    pi.view = { ...pi.view, ...change }
    move()
  }
  return { pi, routes, answer, changes, other }
}

const STALE = "The settings changed in the meantime. Check what this page shows now, then try again"
const OPEN_LIMITS = { opening_per_h: 9, risky_per_h: 9, all_per_min: 9 }
const MASTER = "Accept commands from Sentry Mate"

test("type a number, then press a switch: the press counts, and goes to the Pi after the number", async () => {
  const on = pairedView({ control_on: true, limits: OPEN_LIMITS })
  on.groups = (on.groups as { name: string; on: boolean }[]).map((g) => ({ ...g, on: g.name === "access" }))
  const boxes = [
    ["Relock seconds", { relock_s: 50 }], ["Opening commands per hour, limit", { limits: { opening_per_h: 50 } }],
    ["Risky commands per hour, limit", { limits: { risky_per_h: 50 } }], ["All commands per minute, limit", { limits: { all_per_min: 50 } }],
  ] as const
  for (const [box, number] of boxes) {
    for (const [name, change] of [[MASTER, { master_on: false }], ["Access", { groups: { access: false } }]] as const) {
      const { routes, answer, changes } = slowPi(on)
      await render(routes, async (dom) => {
        await dom.type(box, "50")
        await dom.press(box, dom.input(name))
        assert.equal(dom.input(name).checked, false, `${box}, ${name}: the press shows at once`)
        const off = name === MASTER
        assert.deepEqual(changes(dom), off ? [number, change] : [number], "only master off does not wait for the number's answer")
        await answer(dom, off ? 2 : 1)
        assert.deepEqual(changes(dom), [number, change])
        assert.equal(dom.input(name).checked, false, `${box}, ${name}: the number's answer does not turn it back on`)
        assert.equal(dom.input(box).value, "50")
        assert.equal(/Saving\.\.\./.test(dom.text()), off, "the Pi has not turned control off yet")
        await answer(dom)
        assert.equal(dom.input(name).checked, false)
        assert.equal(dom.input(box).value, "50")
        assert.doesNotMatch(dom.text(), /Saving\.\.\./)
      })
    }
  }
})

test("type a number, then press a button or a car-code switch: the press counts there too", async () => {
  const { routes, answer, changes } = slowPi(pairedView({
    control_on: true, limits: OPEN_LIMITS, sentry_hold: { since_ms: 1_765_390_000_000 },
    car_codes: { required: false, slots: [{ id: "cc-1a2b3c4d", label: "Anna", locked_until_ms: null }], max: 16 },
  }))
  const box = "Relock seconds"
  const required = "Require a car code for risky commands"
  await render(routes, async (dom) => {
    await dom.type(box, "50")
    await dom.press(box, dom.button("Release the Sentry hold"))
    await answer(dom)
    await answer(dom)
    assert.deepEqual(changes(dom), [{ relock_s: 50 }, { confirm: true }])
    await dom.type(box, "70")
    await dom.press(box, dom.input(required))
    await answer(dom)
    assert.equal(dom.input(required).checked, true, "the number's answer does not turn it back off")
    await answer(dom)
    assert.deepEqual(changes(dom).slice(2), [{ relock_s: 70 }, { on: true }])
    assert.equal(dom.input(required).checked, true)
    const noLimit = dom.container.querySelector('div[aria-label="All commands per minute"] button') as unknown as HTMLButtonElement
    await dom.type(box, "80")
    await dom.press(box, noLimit)
    await answer(dom)
    await answer(dom)
    assert.deepEqual(changes(dom).slice(4), [{ relock_s: 80 }, { limits: { all_per_min: null } }])
  })
})

test("a later number stays over the answer of an earlier one, and a refused number does not stop the switch", async () => {
  const { pi, routes, answer, changes } = slowPi(pairedView({ control_on: true, limits: OPEN_LIMITS }))
  const box = "Relock seconds"
  const leave = async (dom: Dom) => {
    await act(async () => dom.input(box).blur())
    await dom.settle()
  }
  await render(routes, async (dom) => {
    await dom.type(box, "50")
    await leave(dom)
    await dom.type(box, "70")
    await leave(dom)
    await answer(dom)
    assert.equal(dom.input(box).value, "70")
    await answer(dom)
    assert.equal(dom.input(box).value, "70")
    await dom.type(box, "90")
    await dom.press(box, dom.input(MASTER))
    pi.refuse = true
    await answer(dom, 2)
    pi.refuse = false
    assert.match(dom.text(), /The Pi said no/)
    assert.equal(dom.input(box).value, "70", "the Pi's number is back")
    const row = dom.input(box).closest("[role=group]")!.textContent
    assert.match(row, /The Pi said no/, "with the number, so that it moves no switch")
    await answer(dom)
    assert.deepEqual(changes(dom), [{ relock_s: 50 }, { relock_s: 70 }, { relock_s: 90 }, { master_on: false }])
    assert.equal(dom.input(MASTER).checked, false)
    assert.match(dom.text(), /The Pi said no/, "the refusal stays to be read")
  })
})

test("master off is sent at once, whatever another card waits for, and an earlier answer does not show it on", async () => {
  const { routes, answer, changes } = slowPi(pairedView({
    control_on: true, car_codes: { required: false, slots: [{ id: "cc-1a2b3c4d", label: "Anna", locked_until_ms: null }], max: 16 },
  }))
  await render(routes, async (dom) => {
    await dom.click(dom.input("Require a car code for risky commands"))
    await dom.click(dom.input(MASTER))
    assert.deepEqual(changes(dom), [{ on: true }, { master_on: false }])
    await answer(dom, 2)
    assert.equal(dom.input(MASTER).checked, false)
    await answer(dom)
    assert.equal(dom.input(MASTER).checked, false)
    assert.equal(dom.input("Require a car code for risky commands").checked, true)
    assert.doesNotMatch(dom.text(), /Saving\.\.\./)
  })
})

test("master on, then off: the Pi ends with off, and an on that was not sent yet is never sent", async () => {
  const off = { master_on: false }
  const started = slowPi(pairedView())
  await render(started.routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    assert.deepEqual(started.changes(dom), [{ master_on: true }, off])
    await started.answer(dom, 2)
    assert.equal(dom.input(MASTER).checked, false, "the on's answer does not show it on")
    await started.answer(dom)
    assert.deepEqual(started.changes(dom), [{ master_on: true }, off], "an off that was answered is not sent again")
    assert.equal(dom.input(MASTER).checked, false)
    assert.equal(started.pi.view.control_on, false)
  })
  const queued = slowPi(pairedView())
  await render(queued.routes, async (dom) => {
    await dom.type("Relock seconds", "50")
    await dom.press("Relock seconds", dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    await queued.answer(dom, 2)
    await queued.answer(dom)
    assert.deepEqual(queued.changes(dom), [{ relock_s: 50 }, off])
    assert.equal(dom.input(MASTER).checked, false)
    // An on after the off is a new choice, and is sent.
    await dom.click(dom.input(MASTER))
    await queued.answer(dom)
    assert.equal(dom.input(MASTER).checked, true)
  })
})

test("a change the Pi never answers ends at its time limit, and the ones behind it go out", async () => {
  const limits: AbortController[] = []
  const realTimeout = AbortSignal.timeout
  AbortSignal.timeout = (ms) => {
    assert.equal(ms, 15_000)
    const limit = new AbortController()
    limits.push(limit)
    return limit.signal
  }
  try {
    const { routes, changes } = slowPi(pairedView({ control_on: true, limits: OPEN_LIMITS }))
    await render(routes, async (dom) => {
      await dom.type("Relock seconds", "50")
      await dom.press("Relock seconds", dom.input("Access"))
      assert.deepEqual(changes(dom), [{ relock_s: 50 }])
      await act(async () => limits.forEach((limit) => limit.abort()))
      await dom.settle()
      assert.deepEqual(changes(dom), [{ relock_s: 50 }, { groups: { access: true } }])
      assert.match(dom.text(), /The Pi did not answer in time\. Check what this page shows, then try again\./)
      assert.equal(dom.input("Relock seconds").value, "60", "the Pi's number is back")
    })
  } finally {
    AbortSignal.timeout = realTimeout
  }
})

test("an error line under a number comes and goes only after the press, so that it moves nothing from under it", async () => {
  for (const [box, first] of [["Relock seconds", "relock_s"], ["All commands per minute, limit", "limits"]] as const) {
    let refuse = true
    const view = pairedView({ control_on: true, limits: OPEN_LIMITS, sentry_hold: { since_ms: 1_765_390_000_000 } })
    await render((method, url) => {
      if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
      if (url.endsWith("/settings") && refuse) return { status: 400, body: { error: "The Pi said no", code: "bad_request" } }
      return { body: method === "GET" || url.endsWith("/settings") ? view : { ...view, sentry_hold: null } }
    }, async (dom) => {
      const release = () => dom.button("Release the Sentry hold")
      await dom.type(box, "50")
      await dom.press(box, release(), () => assert.doesNotMatch(dom.text(), /The Pi said no/, `${first}: not yet`))
      assert.match(dom.text(), /The Pi said no/)
      refuse = false
      await dom.type(box, "51")
      await dom.press(box, dom.input("Access"), () => assert.match(dom.text(), /The Pi said no/, `${first}: still there`))
      assert.doesNotMatch(dom.text(), /The Pi said no/)
    })
  }
})

test("a read that started before a change was answered does not put the old state back", async () => {
  const { pi, routes, answer } = slowPi(pairedView({ control_on: true }))
  let poll: (() => void) | null = null
  let finishRead: (() => void) | null = null
  let hold = false
  const realSetInterval = globalThis.setInterval
  globalThis.setInterval = ((fn: () => void) => { poll = fn; return 0 }) as unknown as typeof setInterval
  try {
    await render((method, url, body) => {
      if (!hold || method !== "GET" || url !== "/api/carlink") return routes(method, url, body)
      const old = pi.view
      return new Promise((resolve) => { finishRead = () => resolve({ body: old }) })
    }, async (dom) => {
      hold = true
      await act(async () => poll!())
      await dom.click(dom.input(MASTER))
      await answer(dom)
      finishRead!()
      await dom.settle()
      assert.equal(dom.input(MASTER).checked, false)
    })
  } finally {
    globalThis.setInterval = realSetInterval
  }
})

test("the limits name what is never limited, and charge-stop is not among it", async () => render(
  (method, url) => method === "GET" && url === "/api/carlink" ? { body: pairedView() } : { body: emptyLog },
  async ({ text }) => {
    assert.match(text(), /Lock, stopping the trunk, the bed cover or the warm-up test, cancel and Sentry Mate's own connection checks always go through and are not counted\./)
    assert.doesNotMatch(text(), /the stop commands/)
  },
))

/** The time limit of every call, ended by hand. */
async function withLimits(run: (end: () => Promise<void>) => Promise<void>) {
  const realTimeout = AbortSignal.timeout
  let limits: AbortController[] = []
  AbortSignal.timeout = () => {
    const limit = new AbortController()
    limits.push(limit)
    return limit.signal
  }
  try {
    await run(() => act(async () => {
      const now = limits
      limits = []
      for (const limit of now) limit.abort()
    }))
  } finally {
    AbortSignal.timeout = realTimeout
  }
}

/** The area with a button that leaves it and one that comes back, as Settings mounts it. */
function AreaWithExit() {
  const [visit, setVisit] = useState(0)
  return createElement("div", {},
    createElement("button", { onClick: () => setVisit((n) => n + 1) }, visit % 2 ? "Come back" : "Leave"),
    visit % 2 ? null : createElement(CarlinkArea, { key: visit }))
}

test("an on that comes to the Pi after a newer off is refused, and the page shows off without an error", async () => {
  const { pi, routes, answer, changes } = slowPi(pairedView())
  await render(routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    await answer(dom, 2, 1)
    assert.equal(dom.input(MASTER).checked, false)
    assert.doesNotMatch(dom.text(), /Saving\.\.\./)
    await answer(dom)
    assert.equal(pi.view.control_on, false)
    assert.equal(dom.input(MASTER).checked, false)
    assert.deepEqual(changes(dom), [{ master_on: true }, { master_on: false }])
    assert.doesNotMatch(dom.text(), /The settings changed in the meantime/, "the owner pressed off: nothing to do")
    // The next on is a new choice, on the newest state.
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.equal(pi.view.control_on, true)
  })
})

test("a timed-out on that gets to the Pi after the off stays refused", async () => withLimits(async (end) => {
  const { pi, routes, answer } = slowPi(pairedView())
  await render(routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await end()
    await dom.settle()
    assert.match(dom.text(), /The Pi did not answer in time/)
    assert.equal(dom.input(MASTER).checked, false, "what the Pi has")
    // On again, then off, both answered; only then the first on gets there.
    await dom.click(dom.input(MASTER))
    await answer(dom, 2, 1)
    assert.equal(pi.view.control_on, true)
    await dom.click(dom.input(MASTER))
    await answer(dom, 2, 1)
    await answer(dom)
    assert.equal(pi.view.control_on, false)
    assert.equal(dom.input(MASTER).checked, false)
  })
}))

test("several quick changes in a row all reach the Pi, each on the answer of the one before", async () => {
  const { pi, routes, answer } = slowPi(pairedView({ limits: OPEN_LIMITS }))
  await render(routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.input("Access"))
    await dom.click(dom.input("Media"))
    await dom.type("Relock seconds", "90")
    await act(async () => dom.input("Relock seconds").blur())
    for (let i = 0; i < 4; i++) await answer(dom)
    const revs = dom.sent.filter((call) => call.method === "PUT").map((call) => (call.body as { settings_rev?: string }).settings_rev)
    assert.deepEqual(revs, ["a-0", "a-1", "a-2", "a-3"])
    const on = (pi.view.groups as { name: string; on: boolean }[]).filter((g) => g.on).map((g) => g.name)
    assert.deepEqual([pi.view.control_on, pi.view.relock_s, on], [true, 90, ["access", "media"]])
    assert.doesNotMatch(dom.text(), /The settings changed/)
  })
})

test("two pages: a change on old settings is refused, the real state is shown, and the next press counts", async () => {
  const { pi, routes, answer, changes, other } = slowPi(pairedView())
  await render(routes, async (dom) => {
    other({ relock_s: 120 })
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.match(dom.text(), /The settings changed in the meantime\. Check what this page shows now/)
    assert.equal(dom.input(MASTER).checked, false)
    assert.equal(dom.input("Relock seconds").value, "120", "read again at once")
    assert.deepEqual(changes(dom), [{ master_on: true }], "an on is not sent again by itself")
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.equal(pi.view.control_on, true)
    assert.doesNotMatch(dom.text(), /The settings changed/)
    // An off passes whatever the other page did.
    other({ relock_s: 130 })
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.equal(pi.view.control_on, false)
  })
})

test("an on that waits never takes the revision of an off the owner pressed on another page", async () => {
  const { pi, routes, answer, other } = slowPi(pairedView({
    car_codes: { required: false, slots: [{ id: "cc-1a2b3c4d", label: "Anna", locked_until_ms: null }], max: 16 },
  }))
  let poll: (() => void) | null = null
  const realSetInterval = globalThis.setInterval
  globalThis.setInterval = ((fn: () => void) => { poll = fn; return 0 }) as unknown as typeof setInterval
  try {
    await render(routes, async (dom) => {
      await dom.click(dom.input("Require a car code for risky commands"))
      await dom.click(dom.input(MASTER))
      other({ control_on: false })
      await act(async () => poll!())
      await dom.settle()
      await answer(dom)
      await answer(dom)
      assert.equal(pi.view.control_on, false)
      assert.equal(dom.input(MASTER).checked, false)
      assert.match(dom.text(), /The settings changed in the meantime/)
    })
  } finally {
    globalThis.setInterval = realSetInterval
  }
})

test("an off from before another page's off does not let the on behind it through", async () => {
  const first = pairedView({ control_on: true })
  // Master off, then on.
  const master = slowPi(first)
  await render(master.routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    master.other({ control_on: false })
    await master.answer(dom)
    await master.answer(dom)
    assert.equal(master.pi.view.control_on, false, "the newest press anywhere was off")
    assert.equal(dom.input(MASTER).checked, false)
    assert.match(dom.text(), /The settings changed in the meantime/)
    // Pressed on what the page shows now, it counts.
    await dom.click(dom.input(MASTER))
    await master.answer(dom)
    assert.equal(master.pi.view.control_on, true)
  })
  // A group off, then master on.
  const group = slowPi(pairedView({ groups: (first.groups as { name: string }[]).map((g) => ({ ...g, on: g.name === "access" })) }))
  await render(group.routes, async (dom) => {
    await dom.click(dom.input("Access"))
    await dom.click(dom.input(MASTER))
    group.other({ control_on: false })
    await group.answer(dom)
    await group.answer(dom)
    assert.equal(group.pi.view.control_on, false)
    assert.deepEqual((group.pi.view.groups as { on: boolean }[]).filter((g) => g.on), [], "the off itself was taken")
    assert.match(dom.text(), /The settings changed in the meantime/)
  })
})

test("a limit that waits behind an off never goes over a newer one set after the return", async () => {
  const first = pairedView({ control_on: true, limits: OPEN_LIMITS })
  const { pi, routes, answer } = slowPi({ ...first, groups: (first.groups as { name: string }[]).map((g) => ({ ...g, on: g.name === "access" })) })
  const box = "All commands per minute, limit"
  const type = async (dom: Dom, text: string) => {
    await dom.type(box, text)
    await act(async () => dom.input(box).blur())
    await dom.settle()
  }
  await render(routes, async (dom) => {
    await dom.click(dom.input("Access"))
    await type(dom, "50")
    await dom.click(dom.button("Leave"))
    await dom.click(dom.button("Come back"))
    await type(dom, "2")
    await answer(dom, 2, 1)
    await answer(dom)
    await answer(dom)
    assert.equal((pi.view.limits as { all_per_min: number }).all_per_min, 2)
  }, AreaWithExit)
})

test("quick changes around an off all count, in whatever order the answers come", async () => {
  // `late` answers reach the page only when let go, after the Pi made the change.
  for (const second of ["limit", "on"]) {
    const { pi, routes, answer } = slowPi(pairedView({ control_on: true, limits: OPEN_LIMITS }))
    let letGo: (() => void) | null = null
    await render((method, url, body) => {
      const reply = routes(method, url, body)
      if ((body as { relock_s?: number } | undefined)?.relock_s === undefined) return reply
      return Promise.resolve(reply).then((got) => new Promise<Answer>((resolve) => { letGo = () => resolve(got) }))
    }, async (dom) => {
      await dom.type("Relock seconds", "90")
      if (second === "limit") {
        await dom.press("Relock seconds", dom.input("All commands per minute, limit"))
        await dom.type("All commands per minute, limit", "5")
        await dom.press("All commands per minute, limit", dom.input(MASTER))
      } else await dom.press("Relock seconds", dom.input(MASTER))
      await dom.click(dom.input(MASTER))
      // The Pi takes the relock seconds, then the off; the off's answer comes first.
      await answer(dom, 2)
      await answer(dom)
      assert.equal(pi.view.control_on, false)
      await act(async () => letGo!())
      await dom.settle()
      if (second === "limit") await answer(dom)
      await answer(dom)
      assert.doesNotMatch(dom.text(), /The settings changed/)
      assert.deepEqual([pi.view.control_on, pi.view.relock_s], [true, 90], second)
      assert.equal((pi.view.limits as { all_per_min: number }).all_per_min, second === "limit" ? 5 : 9)
      assert.equal(dom.input(MASTER).checked, true)
      assert.equal(dom.input("Relock seconds").value, "90")
    })
  }
})

test("leaving the area drops an on that was not sent yet; the old page turns nothing on after the return", async () => {
  const { pi, routes, answer, changes } = slowPi(pairedView({ control_on: true }))
  await render(routes, async (dom) => {
    await dom.type("Relock seconds", "50")
    await dom.press("Relock seconds", dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    await answer(dom, 2, 1)
    await dom.click(dom.button("Leave"))
    await dom.click(dom.button("Come back"))
    assert.equal(dom.input(MASTER).checked, false)
    await answer(dom)
    assert.deepEqual(changes(dom), [{ relock_s: 50 }, { master_on: false }])
    assert.equal(pi.view.control_on, false)
  }, AreaWithExit)
  // The on was on its way already: the off pressed after the return makes it stale.
  const sent = slowPi(pairedView())
  await render(sent.routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.button("Leave"))
    sent.pi.view = { ...sent.pi.view, control_on: true }
    await dom.click(dom.button("Come back"))
    await dom.click(dom.input(MASTER))
    await sent.answer(dom, 2, 1)
    await sent.answer(dom)
    assert.equal(sent.pi.view.control_on, false)
  }, AreaWithExit)
})

test("off while a number hangs: sent at once, and not again once answered, so another page's on stays", async () => withLimits(async (end) => {
  const { pi, routes, answer, changes, other } = slowPi(pairedView({ control_on: true }))
  await render(routes, async (dom) => {
    await dom.type("Relock seconds", "50")
    await dom.press("Relock seconds", dom.input(MASTER))
    await answer(dom, 2, 1)
    assert.equal(pi.view.control_on, false)
    other({ control_on: true, relock_watches: 1 })
    await end()
    await dom.settle()
    assert.deepEqual(changes(dom), [{ relock_s: 50 }, { master_on: false }])
    assert.deepEqual([pi.view.control_on, pi.view.relock_watches], [true, 1])
    assert.equal(dom.input(MASTER).checked, true, "the real state is read again")
  })
}))

test("an off without any answer is sent once more, but not after a newer press", async () => withLimits(async (end) => {
  const lost = slowPi(pairedView({ control_on: true }))
  await render(lost.routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await end()
    await dom.settle()
    assert.deepEqual(lost.changes(dom), [{ master_on: false }, { master_on: false }])
    assert.equal(dom.input(MASTER).checked, false, "still on its way")
    await end()
    await dom.settle()
    assert.equal(lost.changes(dom).length, 2, "only once more")
    assert.match(dom.text(), /The Pi did not answer in time/)
    assert.equal(dom.input(MASTER).checked, true, "what the Pi has")
  })
  const newer = slowPi(pairedView({ control_on: true }))
  await render(newer.routes, async (dom) => {
    await dom.click(dom.input(MASTER))
    await dom.click(dom.input(MASTER))
    await end()
    await dom.settle()
    assert.deepEqual(newer.changes(dom), [{ master_on: false }, { master_on: true }])
  })
}))

test("a Pi that restarted in between refuses an on from before, and the page reads its new state", async () => {
  const { pi, routes, answer } = slowPi(pairedView())
  await render(routes, async (dom) => {
    pi.view = { ...pi.view, settings_rev: "b-0" }
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.equal(pi.view.control_on, false)
    await dom.click(dom.input(MASTER))
    await answer(dom)
    assert.equal(pi.view.control_on, true)
  })
})

test("an answer that comes after a newer one does not show control on again", async () => {
  const on = pairedView({ control_on: true, settings_rev: "a-0" })
  let late: (() => void) | null = null
  let answered = false
  await render((method, url, body) => {
    if (url.startsWith("/api/carlink/log")) return { body: emptyLog }
    // No read covers it up.
    if (method === "GET") return answered ? new Promise(() => {}) : { body: on }
    answered = true
    if ((body as { master_on?: boolean }).master_on === false) {
      return { body: { ...on, control_on: false, relock_s: 50, settings_rev: "a-2" } }
    }
    return new Promise((resolve) => { late = () => resolve({ body: { ...on, relock_s: 50, settings_rev: "a-1" } }) })
  }, async (dom) => {
    await dom.type("Relock seconds", "50")
    await dom.press("Relock seconds", dom.input(MASTER))
    late!()
    await dom.settle()
    assert.equal(dom.input(MASTER).checked, false)
    assert.equal(dom.input("Relock seconds").value, "50")
    await dom.click(dom.input(MASTER))
    assert.deepEqual(dom.sent.at(-1)?.body, { master_on: true, settings_rev: "a-2" })
  })
})

test("Pi log: an older page that comes after the list went back to the newest is dropped, not appended after a gap", async () => {
  const entry = (n: number) => ({ n, at_ms: 1_765_390_000_000, kind: "cmd", line: JSON.stringify({ n, kind: "cmd" }) })
  const page = (top: number, more: boolean) => ({ head_n: top, more, entries: Array.from({ length: 50 }, (_, i) => entry(top - i)) })
  let head = 200
  let release: (() => void) | null = null
  function Card() {
    const [headN, setHeadN] = useState(200)
    return createElement("div", {},
      createElement("button", { onClick: () => setHeadN(202) }, "Grow"),
      createElement(PiLogCard, { headN }))
  }
  await render(async (_method, url) => {
    if (url === "/api/carlink/log?limit=50") return { body: page(head, true) }
    if (url === "/api/carlink/log?before=151&limit=50") {
      // The older page waits until the list was reset to the newest one.
      await new Promise<void>((resolve) => { release = resolve })
      return { body: page(150, true) }
    }
    return { status: 404, body: {} }
  }, async (dom) => {
    const shown = () => [...dom.container.querySelectorAll("li summary span.font-mono")].map((el) => el.textContent!.trim())
    assert.equal(shown()[0], "#200")
    assert.equal(shown().at(-1), "#151")
    await dom.click(dom.button("Older"))
    assert.ok(release, "the older page was asked for")
    head = 202
    await dom.click(dom.button("Grow"))
    assert.equal(shown()[0], "#202")
    release!()
    await dom.settle()
    await dom.settle()
    assert.equal(shown().length, 50, "the late older page is not appended")
    assert.equal(shown().at(-1), "#153")
    assert.ok(!shown().includes("#150"))
    // Older still works from the list as it is now.
    assert.equal(dom.button("Older").disabled, false)
  }, Card)
})
