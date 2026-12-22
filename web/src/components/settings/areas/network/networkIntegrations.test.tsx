import assert from "node:assert/strict"
import test from "node:test"
import { act, createElement, type ReactNode } from "react"
import { MemoryRouter } from "react-router-dom"
import { Window } from "happy-dom"
import { configDraft, resetConfigDraftForTests } from "../../../../lib/settings/configDraft.ts"
import { HotspotRows } from "./HotspotRows.tsx"
import { WifiPreferenceRow } from "./ConnectionRows.tsx"
import type { PiStatus } from "../../../../lib/api.ts"
import { TravelModeRows } from "./TravelModeRows.tsx"
import { BackupRestore } from "../system/BackupRestore.tsx"
import IntegrationsArea from "../../../../pages/settings/areas/IntegrationsArea.tsx"

interface Harness {
  container: HTMLElement
  writes: { url: string; body: string }[]
  render: (node: ReactNode) => Promise<void>
  settle: () => Promise<void>
  switchFor: (label: string) => HTMLInputElement
  type: (input: HTMLInputElement, value: string) => Promise<void>
  text: () => string
}

/** Cards that open the Pi's live channel get one that never connects. */
class QuietSocket {
  readyState = 0
  close() {}
  send() {}
  addEventListener() {}
  removeEventListener() {}
}

async function harness(
  config: Record<string, string>,
  prefs: Record<string, string>,
  reply: (url: string) => unknown,
  run: (h: Harness) => Promise<void>,
) {
  const win = new Window({ url: "http://localhost/settings" })
  const values = {
    window: win, document: win.document, navigator: win.navigator, localStorage: win.localStorage,
    Element: win.Element, HTMLElement: win.HTMLElement, CustomEvent: win.CustomEvent, WebSocket: QuietSocket, IS_REACT_ACT_ENVIRONMENT: true,
  }
  const descriptors = Object.keys(values).map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)] as const)
  for (const [key, value] of Object.entries(values)) Object.defineProperty(globalThis, key, { configurable: true, value })
  const oldFetch = globalThis.fetch
  const writes: Harness["writes"] = []
  globalThis.fetch = async (input, init) => {
    const url = String(input)
    if (init?.method && init.method !== "GET") writes.push({ url: `${init.method} ${url}`, body: String(init.body ?? "") })
    if (url === "/api/setup/config") return Response.json(Object.fromEntries(Object.entries(config).map(([key, value]) => [key, { value, active: true }])))
    if (url === "/api/config/preference") return Response.json(prefs)
    return Response.json(reply(url) ?? {})
  }
  resetConfigDraftForTests()
  const { createRoot } = await import("react-dom/client")
  const container = win.document.createElement("div") as unknown as HTMLElement
  win.document.body.append(container as never)
  const root = createRoot(container)
  const settle = () => act(async () => { await new Promise((resolve) => setTimeout(resolve, 20)) })
  try {
    await run({
      container, writes,
      render: async (node) => {
        await act(async () => root.render(createElement(MemoryRouter, {}, node)))
        await settle()
        await settle()
      },
      settle,
      switchFor: (label) => {
        const input = container.querySelector(`input[role="switch"][aria-label="${label}"]`)
        assert.ok(input, `expected a ${label} switch`)
        return input as HTMLInputElement
      },
      type: async (input, value) => {
        await act(async () => {
          Object.getOwnPropertyDescriptor(win.HTMLInputElement.prototype, "value")!.set!.call(input, value)
          input.dispatchEvent(new win.Event("input", { bubbles: true }) as unknown as Event)
        })
        await settle()
      },
      text: () => container.textContent ?? "",
    })
  } finally {
    await act(async () => root.unmount())
    resetConfigDraftForTests()
    globalThis.fetch = oldFetch
    for (const [key, descriptor] of descriptors) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor)
      else Reflect.deleteProperty(globalThis, key)
    }
    win.close()
  }
}

const PASSWORD_ERROR = "WiFi Access Point password must be at least 8 characters."

test("the hotspot switch stages the wizard's keys and checks the password inline", async () => harness({}, {}, () => ({}), async (h) => {
  await h.render(createElement(HotspotRows))
  assert.equal(h.switchFor("Wi-Fi access point").checked, false)
  assert.equal(h.container.querySelector('input[aria-label="Access point name"]'), null)

  await act(async () => h.switchFor("Wi-Fi access point").click())
  assert.equal(configDraft.getState().draft.AP_SSID, "SENTRYUSB WIFI")
  assert.ok(h.text().includes(PASSWORD_ERROR))

  await h.type(h.container.querySelector('input[aria-label="Access point password"]') as HTMLInputElement, "12345678")
  assert.ok(!h.text().includes(PASSWORD_ERROR))

  await act(async () => h.switchFor("Wi-Fi access point").click())
  const { draft } = configDraft.getState()
  assert.deepEqual([draft.AP_SSID, draft.AP_PASS, draft.AP_IP], ["", "", ""])
  assert.deepEqual(h.writes, [], "restart settings are staged, not saved")
}))

test("Travel Mode switches are locked while an archive runs", async () => harness({}, {}, (url) => url.endsWith("/drives/status")
  ? { archiving: true }
  : url.endsWith("/travel-mode/status") ? { enabled: false, half_snapshots: false, fast_retry: false, snapshot_interval_sec: 3480 } : {}, async (h) => {
  await h.render(createElement(TravelModeRows))
  assert.equal(h.switchFor("Travel Mode").disabled, true)
  assert.equal(h.switchFor("Retry quickly after failures").disabled, true)
  assert.ok(h.text().includes("wait for it to finish to change Travel Mode"))
  assert.ok(h.text().includes("Every 58 min") && h.text().includes("Every 29 min"))
}))

test("Community switches save preferences and both off shows the wizard's note", async () => harness(
  { HOME_ASSISTANT_ENABLED: "false" },
  { community_wraps_enabled: "disabled", community_chimes_enabled: "disabled" },
  () => ({}),
  async (h) => {
    let events = 0
    window.addEventListener("community-prefs-changed", () => { events++ })
    await h.render(createElement(IntegrationsArea))
    assert.equal(h.switchFor("Let Home Assistant read this Sentry USB").checked, false)
    assert.ok(h.text().includes("Both features disabled. The Community tab will be hidden"))

    await act(async () => h.switchFor("Wraps & License Plates").click())
    await h.settle()
    assert.ok(!h.text().includes("Both features disabled"))
    assert.deepEqual(h.writes.map((write) => [write.url, JSON.parse(write.body)]), [
      ["PUT /api/config/preference", { key: "community_wraps_enabled", value: "enabled" }],
    ])
    assert.equal(events, 1)
  },
))

test("Home Assistant connections show while the switch is on, with Revoke behind a yes", async () => harness(
  {}, {},
  (url) => url === "/api/home-assistant"
    ? { enabled: true, auth_required: true, connections: [{ id: "a1", name: "Home Assistant", created_at: null, last_used_at: null }] }
    : {},
  async (h) => {
    await h.render(createElement(IntegrationsArea))
    assert.equal(h.switchFor("Let Home Assistant read this Sentry USB").checked, true)
    const revoke = h.container.querySelector('button[aria-label="Revoke Home Assistant"]') as HTMLButtonElement
    assert.ok(revoke)
    await act(async () => revoke.click())
    assert.ok(h.text().includes("Revoke Home Assistant? It stops getting this Sentry USB's status until it signs in again."))
    const yes = [...h.container.querySelectorAll("button")].find((button) => button.textContent === "Yes, revoke")!
    await act(async () => yes.click())
    await h.settle()
    assert.deepEqual(h.writes.map((write) => write.url), ["DELETE /api/home-assistant/connections/a1"])
    assert.ok(h.text().includes("No Home Assistant has signed in yet."))
  },
))

test("the Network area draws its groups, and a ?travel=1 link is handled", async () => harness({ AP_SSID: "Road", AP_PASS: "12345678" }, {}, () => ({}), async (h) => {
  const { SettingsShellContext } = await import("../../../../pages/settings/shellContext.ts")
  const { default: NetworkArea } = await import("../../../../pages/settings/areas/NetworkArea.tsx")
  let handled = 0
  const shell = {
    status: null, refreshStatus: async () => {}, version: null, hostname: null, runSetup: () => {}, setupBusy: false,
    travelModeRequested: true, clearTravelModeRequest: () => { handled++ },
  }
  await h.render(createElement(SettingsShellContext.Provider, { value: shell }, createElement(NetworkArea)))
  for (const text of ["Connection", "Hotspot", "Away Mode", "Sentry Cloud", "Device hostname", "Travel Mode"]) {
    assert.ok(h.text().includes(text), text)
  }
  assert.equal(h.switchFor("Wi-Fi access point").checked, true)
  assert.ok(handled >= 1)
}))

function wifiStatus(extra: Partial<PiStatus>): PiStatus {
  const adapter = (device: string, kind: "usb" | "builtin", connected: boolean) => ({
    device, kind, connected, ssid: "", ip: "", freq: "", strength: "", rx_bps: 0, tx_bps: 0, rate_state: "disconnected",
  })
  return {
    wifi_adapters: [adapter("wlan0", "builtin", true), adapter("wlan1", "usb", false)],
    ...extra,
  } as unknown as PiStatus
}

test("the preferred Wi-Fi adapter shows with two adapters, saves the choice and explains a backup", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "usb" }, {}, () => ({}),
  async (h) => {
    const status = wifiStatus({
      wifi_preference: {
        setting: "usb", preferred: "", backup: "wlan0", in_use: "wlan0", backup_active: true, standby: "",
        reason: "the USB adapter is not on USB (last seen 1-1.2 (USB 2))", since: 0, note: "", usb_adapter: "1-1.2 (USB 2)",
        usb_missing: true, window_seconds: 300,
      },
    })
    await h.render(createElement(WifiPreferenceRow, { status }))
    const pressed = h.container.querySelector('[aria-label="Preferred Wi-Fi adapter"] button[aria-pressed="true"]')
    assert.equal(pressed?.textContent, "USB adapter")
    assert.ok(h.text().includes("In use now: Internal Wi-Fi (wlan0)"))
    assert.ok(h.text().includes("Backup in use: the USB adapter is not on USB (last seen 1-1.2 (USB 2))"))

    const auto = [...h.container.querySelectorAll("button")].find((button) => button.textContent === "Automatic")!
    await act(async () => auto.click())
    await h.settle()
    assert.equal(configDraft.getState().draft.PREFERRED_WIFI_ADAPTER, "auto")
  },
))

test("the preferred Wi-Fi adapter shows with one adapter (USB off the bus) and can be set to USB", async () => harness(
  {}, {}, () => ({}),
  async (h) => {
    // The owner's case: the USB adapter dropped off USB, only wlan0 is left,
    // and the setting is still Automatic. It must be possible to pick USB now.
    const one = wifiStatus({
      wifi_preference: {
        setting: "auto", preferred: "", backup: "", in_use: "wlan0", backup_active: false, standby: "", reason: "",
        since: 0, note: "", usb_adapter: "2-2 (USB 3)", usb_missing: true, window_seconds: 300,
      },
    })
    one.wifi_adapters = one.wifi_adapters!.slice(0, 1)
    await h.render(createElement(WifiPreferenceRow, { status: one }))
    assert.ok(h.text().includes("Preferred Wi-Fi adapter"))
    assert.ok(h.text().includes("Only one Wi-Fi adapter is present now. The USB adapter was last seen on 2-2 (USB 3) and is not on USB now."))
    const usb = [...h.container.querySelectorAll("button")].find((button) => button.textContent === "USB adapter")!
    assert.ok(!usb.disabled)
    await act(async () => usb.click())
    await h.settle()
    assert.equal(configDraft.getState().draft.PREFERRED_WIFI_ADAPTER, "usb")
    // Both adapters back: the one-adapter note goes away.
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({}) }))
    assert.ok(!h.text().includes("Only one Wi-Fi adapter"))
  },
))

test("the preferred Wi-Fi adapter names Ethernet and shows the backup note only while the backup carries the traffic", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "usb" }, {}, () => ({}),
  async (h) => {
    const pref = {
      setting: "usb" as const, preferred: "wlan1", backup: "wlan0", in_use: "eth0", backup_active: true, standby: "",
      reason: "wlan1 has had no working link for 5 min", since: 0, note: "", usb_adapter: "1-1.2 (USB 2)",
      usb_missing: false, window_seconds: 300,
    }
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: pref }) }))
    assert.ok(h.text().includes("In use now: Ethernet (eth0)"))
    assert.ok(!h.text().includes("In use now: Internal Wi-Fi"))
    assert.ok(!h.text().includes("Backup in use"))
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: { ...pref, in_use: "wlan1" } }) }))
    assert.ok(h.text().includes("In use now: USB Wi-Fi (wlan1)"))
    assert.ok(!h.text().includes("Backup in use"))
  },
))

test("with both adapters and Automatic, the row suggests the USB adapter", async () => harness(
  {}, {}, () => ({}),
  async (h) => {
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({}) }))
    assert.ok(h.text().includes("Choose USB adapter to make it the main connection"))
    const pressed = h.container.querySelector('[aria-label="Preferred Wi-Fi adapter"] button[aria-pressed="true"]')
    assert.equal(pressed?.textContent, "Automatic")
    // No Wi-Fi at all (and Automatic): nothing to choose.
    const none = wifiStatus({})
    none.wifi_adapters = []
    await h.render(createElement(WifiPreferenceRow, { status: none }))
    assert.ok(!h.text().includes("Preferred Wi-Fi adapter"))
  },
))

test("an alias saved by hand selects the matching choice", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "built-in" }, {}, () => ({}),
  async (h) => {
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({}) }))
    const pressed = h.container.querySelector('[aria-label="Preferred Wi-Fi adapter"] button[aria-pressed="true"]')
    assert.equal(pressed?.textContent, "Internal Wi-Fi")
  },
))

test("Both: the traffic, the connected backup and the last archive's links are shown", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "usb-live" }, {}, () => ({}),
  async (h) => {
    const pref = {
      setting: "usb-live" as const, preferred: "wlan1", backup: "wlan0", in_use: "wlan1", backup_active: false, standby: "",
      reason: "", since: 0, note: "", usb_adapter: "1-1.2 (USB 2)", usb_missing: false, window_seconds: 300,
      backup_mode: "live" as const, backup_connected: true, backup_healthy: true, backup_addr: "192.168.1.7",
      failed_over: false, failover_reason: "", failover_since: 0,
    }
    const links = { links: 2 as const, bps: 41_000_000, single_bps: 28_000_000, reason: "", at: 0 }
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: pref, archive_links: links }) }))
    const pressed = h.container.querySelector('[aria-label="Preferred Wi-Fi adapter"] button[aria-pressed="true"]')
    assert.equal(pressed?.textContent, "Both")
    assert.ok(h.text().includes("Traffic: USB Wi-Fi (wlan1). Backup: Internal Wi-Fi (wlan0) connected."), h.text())
    assert.ok(h.text().includes("Last archive: both links, 41.0 MB/s (USB alone 28.0 MB/s)"))
    assert.ok(!h.text().includes("Backup in use"))
    assert.ok(!h.text().includes("Traffic on the backup"))

    // Moved to the backup, and the last archive went over one link.
    const moved = { ...pref, in_use: "wlan0", backup_active: true, reason: "wlan1: gateway not answering for 15 s",
      failed_over: true, failover_reason: "wlan1: gateway not answering for 15 s" }
    const one = { links: 1 as const, bps: 29_000_000, single_bps: 28_000_000, reason: "both links were not faster (29.0 MB/s vs 28.0 MB/s over wlan1 alone)", at: 0 }
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: moved, archive_links: one }) }))
    assert.ok(h.text().includes("Traffic: Internal Wi-Fi (wlan0)."))
    assert.ok(h.text().includes("Traffic on the backup: wlan1: gateway not answering for 15 s. It moves back after the USB adapter has worked for 5 min."))
    assert.ok(h.text().includes("Last archive: one link: both links were not faster (29.0 MB/s vs 28.0 MB/s over wlan1 alone)."))
    assert.ok(!h.text().includes("Backup in use"))

    const refused = { links: 1 as const, bps: 0, single_bps: 0, reason: "second connection refused: mount error(13)", at: 0 }
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: { ...pref, backup_connected: false }, archive_links: refused }) }))
    assert.ok(h.text().includes("Backup: Internal Wi-Fi (wlan0) not connected."))
    assert.ok(h.text().includes("Last archive: one link: second connection refused"))
  },
))

test("Both can be chosen, and the old standby status is not read as Both", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "usb" }, {}, () => ({}),
  async (h) => {
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({}) }))
    const both = [...h.container.querySelectorAll("button")].find((button) => button.textContent === "Both")!
    await act(async () => both.click())
    await h.settle()
    assert.equal(configDraft.getState().draft.PREFERRED_WIFI_ADAPTER, "usb-live")
    // Saved as Both but archiveloop still reports the standby mode (not applied yet): no live notes.
    const pref = {
      setting: "usb" as const, preferred: "wlan1", backup: "wlan0", in_use: "wlan1", backup_active: false, standby: "wlan0",
      reason: "", since: 0, note: "", usb_adapter: "", usb_missing: false, window_seconds: 300,
    }
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({ wifi_preference: pref }) }))
    assert.ok(!h.text().includes("Traffic:"))
    assert.ok(h.text().includes("In use now: USB Wi-Fi (wlan1)"))
  },
))

test("a hand-saved alias of Both selects Both", async () => harness(
  { PREFERRED_WIFI_ADAPTER: "both" }, {}, () => ({}),
  async (h) => {
    await h.render(createElement(WifiPreferenceRow, { status: wifiStatus({}) }))
    const pressed = h.container.querySelector('[aria-label="Preferred Wi-Fi adapter"] button[aria-pressed="true"]')
    assert.equal(pressed?.textContent, "Both")
  },
))

test("quick retry waits for Travel Mode", async () => harness({}, {}, (url) => url.endsWith("/travel-mode/status")
  ? { enabled: false, half_snapshots: false, fast_retry: false, snapshot_interval_sec: 3480 } : {}, async (h) => {
  await h.render(createElement(TravelModeRows))
  assert.equal(h.switchFor("Travel Mode").disabled, false)
  assert.equal(h.switchFor("Retry quickly after failures").disabled, true)
  assert.ok(h.text().includes("Only in Travel Mode"))
}))

const DAY = { timestamp: "2026-12-01T22:10:00Z", size: 2048 }

test("backups list the archive server's, say when it can't be reached, and what a backup or restore left out", async () => {
  let server: unknown = { server: "ok", backups: [{ ...DAY, date: "2026-12-01", location: "archive", filename: "b" }] }
  await harness({}, {}, (url) => {
    if (url === "/api/system/backups") return []
    if (url === "/api/system/backups?server=1") return server
    if (url.startsWith("/api/system/backup?")) return { success: true, partial: true, error: "no route to host", location: "ssd" }
    if (url === "/api/system/restore") return { success: true, date: "2026-12-01", hostname: "", failed: ["SSH key"] }
    return {}
  }, async (h) => {
    const press = async (label: string) => {
      const button = [...h.container.querySelectorAll("button")].find((item) => item.textContent?.trim() === label)
      assert.ok(button, `expected ${label}`)
      await act(async () => button.click())
      await h.settle()
    }
    await h.render(createElement(BackupRestore, { version: null, hostname: null }))
    assert.ok(h.text().includes("Archive server · 2.0 KB"))
    await press("Restore")
    await press("Restore Config")
    assert.ok(h.text().includes("Config partly restored"))
    assert.ok(h.text().includes("Could not restore: SSH key."))
    await press("Back up now")
    assert.ok(h.text().includes("Saved on the Pi, but not on the archive server: no route to host"))
  })
  server = { server: "unreachable", backups: [] }
  await harness({}, {}, (url) => url === "/api/system/backups" ? [] : url === "/api/system/backups?server=1" ? server : {}, async (h) => {
    await h.render(createElement(BackupRestore, { version: null, hostname: null }))
    assert.ok(h.text().includes("can’t be listed right now"))
    assert.ok(!h.text().includes("No backups yet"))
  })
})
