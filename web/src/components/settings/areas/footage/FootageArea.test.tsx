import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement } from "react"
import { Window } from "happy-dom"
import { AreaScopeContext } from "../../rows/rowContext.ts"
import { configDraft, resetConfigDraftForTests } from "../../../../lib/settings/configDraft.ts"
import { SettingsShellContext, type SettingsShell } from "../../../../pages/settings/shellContext.ts"
import { rows } from "../../../../pages/settings/areas/footage.rows.ts"

const NFS = { ARCHIVE_SYSTEM: "nfs", ARCHIVE_SERVER: "nas.test", SHARE_NAME: "/USB", CAM_SIZE: "128G", USE_EXFAT: "true", ARCHIVE_RECENTCLIPS: "true" }

/** The area's live channel never connects here. */
class QuietSocket {
  readyState = 0
  close() {}
  send() {}
  addEventListener() {}
  removeEventListener() {}
}

interface Area {
  container: HTMLElement
  requests: { method: string; url: string; body: string }[]
  text: () => string
  click: (label: string) => Promise<void>
  settle: () => Promise<void>
}

async function withArea(config: Record<string, string>, run: (area: Area) => Promise<void>) {
  const win = new Window({ url: "http://localhost/settings" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, Element: win.Element, HTMLElement: win.HTMLElement,
    WebSocket: QuietSocket, IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const requests: Area["requests"] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    const method = init?.method ?? "GET"
    if (method !== "GET") requests.push({ method, url, body: String(init?.body ?? "") })
    if (url === "/api/setup/config") return Response.json(Object.fromEntries(Object.entries(config).map(([key, value]) => [key, { value, active: true }])))
    if (url === "/api/config/preference") return Response.json({})
    if (url === "/api/system/block-devices") return Response.json([{ path: "/dev/sdz", name: "/dev/sdz (fixture)", size_gb: "1", model: "x" }])
    if (url === "/api/storage/health") return Response.json({ state: "healthy", external: true, repairable: true, device: "/dev/fixture", fstype: "xfs", mounted: true, mountpoint: "/backingfiles", cam_disk_present: true, dmesg_errors: [], last_repair_log: null, disk_health: { checked_at: 1, drives: [
      { device: "sda", roles: ["footage"], kind: "ssd", transport: "usb", model: "Fixture SSD", available: true, health_percent: 93, source: "ata-attr-231", level: "ok", smart_passed: true, power_on_hours: 10, warnings: [], reason: null, checked_at: 1 },
      { device: "mmcblk0", roles: ["system"], kind: "sd", transport: "mmc", model: null, available: false, health_percent: null, source: null, level: "unknown", smart_passed: null, power_on_hours: null, warnings: [], reason: "Not available for SD cards", checked_at: 1 },
    ] } })
    if (url === "/api/system/trigger-sync") return Response.json({ success: true, started: false, message: "The archive server can't be reached. Archiving starts when it can." })
    if (url === "/api/setup/test-archive") return Response.json({ success: true })
    if (url === "/api/setup/find-shares") return Response.json({ shares: [{ path: "/volume1/cam", clients: "*", allowed: true }], pi_address: null })
    return Response.json({})
  }
  resetConfigDraftForTests()
  const { default: FootageArea } = await import("../../../../pages/settings/areas/FootageArea.tsx")
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 30)) })
  const shell: SettingsShell = {
    status: { total_space: String(100 * 2 ** 30), free_space: String(5 * 2 ** 30), num_snapshots: "12" } as SettingsShell["status"],
    refreshStatus: async () => {}, version: null, hostname: null, runSetup: () => {}, setupBusy: false,
    travelModeRequested: false, clearTravelModeRequest: () => {},
  }
  try {
    await act(async () => root.render(
      createElement(SettingsShellContext.Provider, { value: shell },
        createElement(AreaScopeContext.Provider, { value: { area: "footage", filter: null, actionsSlot: null } },
          createElement(FootageArea)))))
    await settle(); await settle()
    await run({
      container, requests, settle,
      text: () => container.textContent ?? "",
      click: async (label) => {
        const button = [...container.querySelectorAll("button")].find((item) => item.textContent?.trim() === label)
        assert.ok(button, `expected a "${label}" button`)
        await act(async () => button.click())
        await settle()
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

test("the rows file has one entry per id", () => {
  const ids = rows.map((row) => row.id)
  assert.equal(new Set(ids).size, ids.length)
})

test("NFS: its fields, Find shares and Test connection", async () => withArea(NFS, async (area) => {
  for (const label of ["Recent clips", "Only Recent Clips from driving", "NFS server", "NFS version", "Export path", "Dashcam", "Use ExFAT filesystem", "95% used", "12 kept", "Healthy", "Drive health:", "93%", "SSD (USB) · Fixture SSD", "Not available for SD cards", "Check again"]) {
    assert.ok(area.text().includes(label), `shows ${label}`)
  }
  assert.ok(area.text().includes("Large dashcam sizes leave very little room for snapshots."), "the 100 GB warning")
  assert.ok(!area.text().includes("Password"), "no SMB fields")

  await area.click("Find shares")
  assert.deepEqual(JSON.parse(area.requests.at(-1)!.body), { ARCHIVE_SYSTEM: "nfs", ARCHIVE_SERVER: "nas.test", NFS_VERSION: "3" })
  await area.click("/volume1/cam")
  assert.equal(configDraft.getState().draft.SHARE_NAME, "/volume1/cam", "choosing a share stages its path")

  await area.click("Test connection")
  const sent = area.requests.at(-1)!
  assert.equal(sent.url, "/api/setup/test-archive")
  assert.equal(JSON.parse(sent.body).SHARE_NAME, "/volume1/cam", "the test uses the staged values")
  assert.ok(area.text().includes("Connection successful"))
}))

test("SMB: switching stages the method, shows the wizard's errors and the Advanced extras", async () => withArea(NFS, async (area) => {
  await area.click("SMB")
  assert.equal(configDraft.getState().draft.ARCHIVE_SYSTEM, "cifs")
  assert.equal(area.requests.length, 0, "a restart setting is staged, not saved")
  assert.ok(!area.text().includes("Share Name is required."), "the export path carries over as the share")
  for (const message of ["Username is required.", "Password is required."]) {
    assert.ok(area.text().includes(message), message)
  }
  const test = [...area.container.querySelectorAll("button")].find((item) => item.textContent === "Test connection")
  assert.equal(test?.disabled, true)
  for (const label of ["Domain", "SMB version", "Unraid SMB compatibility"]) assert.ok(area.text().includes(label), label)
  assert.ok(!area.text().includes("Export path"))
}))

test("Clips uploaded at once: for SMB only, and saved values read as the archive does", async () => {
  await withArea(NFS, async (area) => assert.ok(!area.text().includes("Clips uploaded at once"), "not for NFS"))
  const SMB = { ...NFS, ARCHIVE_SYSTEM: "cifs" }
  for (const [saved, shown] of [["", "Automatic"], ["auto", "Automatic"], ["99", "Automatic"], ["no", "1"], ["8", "8"], ["5", "5"]]) {
    const config = saved ? { ...SMB, ARCHIVE_PARALLEL_CLIPS: saved } : SMB
    await withArea(config, async (area) => {
      const menu = [...area.container.querySelectorAll("button")].find((item) => item.getAttribute("aria-label")?.startsWith("Clips uploaded at once"))
      assert.ok(menu, "has the menu")
      assert.equal(menu.textContent?.trim(), shown, `saved as "${saved}"`)
    })
  }
})

test("Archive now starts a sync", async () => withArea(NFS, async (area) => {
  const slot = area.container.ownerDocument.createElement("div")
  area.container.ownerDocument.body.append(slot)
  // The heading slot is not part of this harness; the button is checked on its own.
  const { ArchiveNowButton } = await import("./ArchiveNowButton.tsx")
  const { createRoot } = await import("react-dom/client")
  const root = createRoot(slot)
  await act(async () => root.render(createElement(ArchiveNowButton)))
  const button = slot.querySelector("button")!
  await act(async () => button.click())
  await area.settle()
  assert.ok(area.requests.some((request) => request.method === "POST" && request.url === "/api/system/trigger-sync"))
  assert.ok(slot.textContent?.includes("The archive server can't be reached"), "shows the Pi's answer")
  await act(async () => root.unmount())
}))

test("Recent clips reads as off when the config has no value, as the Pi treats it", async () => {
  const unset: Record<string, string> = { ...NFS }
  delete unset.ARCHIVE_RECENTCLIPS
  await withArea(unset, async (area) => {
    assert.ok(area.text().includes("Recent clips"))
    assert.ok(!area.text().includes("Only Recent Clips from driving"), "its option waits until Recent clips is on")
  })
})

test("24-hour recording: a 1100 GB dashcam drive shows the switch and a note, not the size warning", async () => withArea({ ...NFS, CAM_SIZE: "1100G" }, async (area) => {
  assert.ok(area.text().includes("24-hour recording"), "the switch row")
  assert.ok(!area.text().includes("Large dashcam sizes leave very little room for snapshots."), "no 100 GB warning")
  assert.ok(area.text().includes("the car keeps up to 24 hours of recent clips"), "the 24-hour note")
  const toggle = area.container.querySelector<HTMLInputElement>('input[role="switch"][aria-label="24-hour recording"]')
  assert.ok(toggle?.checked, "on for 1100G")
  await act(async () => toggle!.click())
  await area.settle()
  assert.equal(configDraft.getState().draft.CAM_SIZE, "40G", "off goes back to the default size")
}))

test("24-hour recording isn't offered when it doesn't fit", async () => withArea({ ...NFS, CAM_SIZE: "40G" }, async (area) => {
  // The fixture's partition is 100 GB.
  assert.ok(!area.container.querySelector('input[aria-label="24-hour recording"]'), "no switch")
}))

test("a dashcam size in TB keeps its unit and decimals", async () => withArea({ ...NFS, CAM_SIZE: "1.2T" }, async (area) => {
  const input = area.container.querySelector<HTMLInputElement>('input[aria-label="Dashcam"]')
  assert.equal(input?.value, "1.2")
  assert.ok(area.text().includes("TB"), "the TB unit")
}))
