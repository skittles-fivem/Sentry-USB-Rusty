import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import { AreaScopeContext } from "../../rows/rowContext.ts"
import { configDraft, resetConfigDraftForTests } from "../../../../lib/settings/configDraft.ts"

const DISK = {
  path: "/dev/sda", id: "usb-Fixture_1-0:0", model: "Fixture SSD", serial: "S1", size_bytes: 2_000_365_289_472, tran: "usb",
  parts: [{ path: "/dev/sda1", size_bytes: 2_000_000_000_000, fstype: "exfat", label: "OLD" }], refusal: null as string | null,
  suggested_gb: 1100, is_car_drive: false,
}
const BASE = {
  removable_mode: false, prepared: false, unsupported: null, active: "sd", usb_cam_size: "", state: null, prepare: null, events: [],
  stores: [{ store: "sd", active: true, mounted: true, cam_bytes: 40 * 2 ** 30, ready: true }, { store: "usb", active: false, mounted: false, cam_bytes: null, ready: false }],
}

async function withDrive(answer: object, disks: object[], run: (page: {
  doc: Document
  posts: { url: string; body: string }[]
  button: (label: string) => HTMLButtonElement
  type: (label: string, value: string) => Promise<void>
  click: (label: string) => Promise<void>
}) => Promise<void>) {
  const win = new Window({ url: "http://localhost/settings" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, Element: win.Element, HTMLElement: win.HTMLElement,
    Event: win.Event, IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, writable: true, value })
  const oldFetch = globalThis.fetch
  const posts: { url: string; body: string }[] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (init?.method === "POST") { posts.push({ url, body: String(init.body ?? "") }); return Response.json({ status: "ok" }) }
    if (url.startsWith("/api/storage/drives")) return Response.json(url.includes("disks=1") ? { ...answer, disks } : answer)
    return Response.json({})
  }
  resetConfigDraftForTests()
  const { UsbDrive } = await import("./UsbDrive.tsx")
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)) })
  const doc = win.document as unknown as Document
  const button = (label: string) => {
    const found = [...doc.querySelectorAll("button")].find((b) => b.textContent?.trim() === label)
    assert.ok(found, `expected a "${label}" button`)
    return found
  }
  try {
    await act(async () => root.render(createElement(AreaScopeContext.Provider, { value: { area: "footage", filter: null, actionsSlot: null } }, createElement(UsbDrive))))
    await settle()
    await run({
      doc, posts, button,
      click: async (label) => { await act(async () => button(label).click()); await settle() },
      type: async (label, value) => {
        const input = doc.querySelector<HTMLInputElement>(`input[aria-label="${label}"]`)
        assert.ok(input, label)
        const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), "value")!.set!
        await act(async () => { setter.call(input, value); input.dispatchEvent(new (win.Event as unknown as typeof Event)("input", { bubbles: true })) })
      },
    })
  } finally {
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) { if (descriptor) Object.defineProperty(globalThis, key, descriptor); else Reflect.deleteProperty(globalThis, key) }
    win.close()
  }
}

test("a drive is erased only after ERASE is typed, and exactly the shown drive is named", async () => withDrive(BASE, [DISK], async (page) => {
  await page.click("Set up a USB drive")
  assert.ok(page.doc.body.textContent?.includes("OLD"), "what is on the drive now")
  assert.equal(page.button("Erase and use this drive").disabled, true)
  await page.type("Type ERASE to confirm", "eras")
  assert.ok(page.doc.body.textContent.includes("Type the whole word ERASE."), "says what is still missing")
  assert.equal(page.button("Erase and use this drive").disabled, true)
  await page.type("Type ERASE to confirm", "ERASE")
  await page.click("Erase and use this drive")
  assert.equal(page.posts.length, 1)
  assert.equal(page.posts[0].url, "/api/storage/usb/prepare")
  assert.deepEqual(JSON.parse(page.posts[0].body), { id: DISK.id, serial: "S1", size_bytes: DISK.size_bytes, cam_size: "1100G", confirm: "ERASE" })
}))

test("a refused drive can't be chosen for erasing", async () => withDrive(BASE, [{ ...DISK, refusal: "This drive is in use." }], async (page) => {
  await page.click("Set up a USB drive")
  assert.ok(page.doc.body.textContent?.includes("This drive is in use."))
  assert.equal(page.button("Erase and use this drive").disabled, true)
  assert.equal(page.doc.querySelector('input[aria-label="Type ERASE to confirm"]'), null)
}))

test("while the car is on the USB drive it can be sent to the SD card; away it can be called back", async () => {
  const state = { state: "usb_active", reason: "", since: 1, dropouts_1h: 0, dropouts_24h: 1, temp_c: 48, switching: false, switch_back_in_s: null, parked: false, present: true, mounted: true, safe_to_unplug: false }
  const on = { ...BASE, removable_mode: true, prepared: true, active: "usb", state, events: [{ time: 10, event: "lost", reason: "disconnect", ssd_temp_c: 61 }] }
  await withDrive(on, [], async (page) => {
    assert.ok(page.doc.body.textContent?.includes("1 dropout today"))
    assert.ok(page.doc.body.textContent?.includes("61 °C"))
    await page.click("Switch to SD now")
    assert.equal(page.posts[0].url, "/api/storage/usb/switch-to-sd")
  })
  await withDrive({ ...on, active: "sd", state: { ...state, state: "held", dropouts_1h: 3 } }, [], async (page) => {
    await page.click("Switch back now")
    assert.equal(page.posts[0].url, "/api/storage/usb/switch-back")
  })
})

test("turned off, the page says when the drive can be unplugged", async () => {
  const state = { state: "usb_active", reason: "", since: 1, dropouts_1h: 0, dropouts_24h: 0, temp_c: null, switching: true, switch_back_in_s: null, parked: false, present: true, mounted: true, safe_to_unplug: false }
  const off = { ...BASE, prepared: true, active: "usb", state }
  await withDrive(off, [], async (page) => {
    assert.ok(page.doc.body.textContent?.includes("Wait before you unplug"))
    assert.ok(!page.doc.body.textContent?.includes("Switch to SD now"))
  })
  await withDrive({ ...off, active: "sd", state: { ...state, state: "away", parked: true, switching: false, mounted: false, safe_to_unplug: true } }, [], async (page) => {
    assert.ok(page.doc.body.textContent?.includes("safe to unplug"))
    assert.ok(!page.doc.body.textContent?.includes("Switch back now"))
  })
})

test("switching the mode off reads the settings again, as switching it on does", async () => {
  const answer = { ...BASE, removable_mode: true, prepared: true }
  let loads = 0
  const load = configDraft.load
  configDraft.load = async () => { loads += 1; return true }
  try {
    await withDrive(answer, [], async (page) => {
      assert.equal(loads, 1)
      answer.removable_mode = false
      await page.click("Use another drive")
      await page.click("Cancel")
      assert.equal(loads, 2)
    })
    loads = 0
    await withDrive({ ...BASE }, [], async () => assert.equal(loads, 0))
  } finally {
    configDraft.load = load
  }
})

test("a data-drive Pi is told why it can't", async () => withDrive({ ...BASE, unsupported: "Everything is on your data drive." }, [], async (page) => {
  assert.ok(page.doc.body.textContent?.includes("Everything is on your data drive."))
  assert.equal(page.doc.querySelectorAll("button").length, 0)
}))

test("setting up a drive shows its steps, then that it is ready until the car has moved", async () => {
  const state = { state: "waiting", reason: "", since: 1, dropouts_1h: 0, dropouts_24h: 0, temp_c: null, switching: false, switch_back_in_s: null, parked: false, present: true, mounted: true, safe_to_unplug: false }
  const on = { ...BASE, removable_mode: true, prepared: true, active: "sd", state }
  const prepare = { running: true, step: "Formatting the drive", error: null, done: false, elapsed_s: 65, finished: null }
  await withDrive({ ...on, prepare }, [], async (page) => {
    const text = page.doc.body.textContent ?? ""
    assert.match(text, /Erase the drive.*Format it.*Turn it on/)
    assert.match(text, /The car keeps recording on the SD card\. You can leave this page\./)
    assert.doesNotMatch(text, /The USB drive is ready/)
  })
  const done = { ...prepare, running: false, done: true, finished: 1000 }
  await withDrive({ ...on, prepare: done }, [], async (page) => assert.match(page.doc.body.textContent ?? "", /The USB drive is readyThe car moves to it at a quiet moment\./))
  for (const moved of [{ active: "usb" }, { events: [{ time: 1100, event: "returned", reason: "", ssd_temp_c: null }] }]) {
    await withDrive({ ...on, prepare: done, ...moved }, [], async (page) => assert.doesNotMatch(page.doc.body.textContent ?? "", /The USB drive is ready/))
  }
})

test("a drive that is ready but not turned on isn't called unprepared", async () => {
  const prepare = { running: false, step: "", error: "The USB drive is ready but could not be turned on.", done: false, finished: 1000 }
  await withDrive({ ...BASE, prepare: { ...prepare, drive_ready: true } }, [], async (page) => {
    assert.match(page.doc.body.textContent ?? "", /ready but could not be turned on/)
    assert.doesNotMatch(page.doc.body.textContent ?? "", /could not be prepared/)
  })
  await withDrive({ ...BASE, prepare: { ...prepare, error: "It broke." } }, [], async (page) => assert.match(page.doc.body.textContent ?? "", /The drive could not be prepared: It broke\./))
})
