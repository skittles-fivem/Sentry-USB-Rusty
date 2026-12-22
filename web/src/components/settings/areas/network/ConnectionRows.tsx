import type { ReactNode } from "react"
import { useState } from "react"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { RowError, SettingRow } from "@/components/settings/rows/SettingsRows"
import { Pill } from "@/components/ui/Pill"
import { Row } from "@/components/ui/StatusTile"
import type { ArchiveLinksStatus, PiStatus, WifiPreferenceStatus } from "@/lib/api"
import { useConfigDraft, useSetting } from "@/lib/settings/configDraft"
import { fieldClass } from "./fieldStyles"

type Adapter = NonNullable<PiStatus["wifi_adapters"]>[number]

/** USB or built-in: from the Pi's own classification, else the old name rule. */
function adapterKind(adapter: Adapter): "usb" | "builtin" {
  return adapter.kind ?? (adapter.device === "wlan0" ? "builtin" : "usb")
}

function adapterLabel(adapter: Adapter): string {
  return adapterKind(adapter) === "usb" ? "USB Wi-Fi" : "Internal Wi-Fi"
}

function Details({ children }: { children: ReactNode }) {
  return <div className="grid max-w-md gap-x-6 gap-y-0.5 sm:grid-cols-2">{children}</div>
}

function AdapterDetails({ adapter }: { adapter: Adapter }) {
  return (
    <div>
      <div className="flex items-center gap-2">
        <span className="t-xs font-medium text-slate-300">
          {adapterLabel(adapter)} ({adapter.device})
        </span>
        <Pill kind={adapter.connected ? "accent" : "slate"}>{adapter.connected ? "Connected" : "Not connected"}</Pill>
      </div>
      {adapter.connected && (
        <Details>
          <Row label="Network" value={adapter.ssid || "—"} />
          <Row label="IP" value={<span className="t-mono">{adapter.ip || "—"}</span>} />
          <Row label="Signal" value={adapter.signal_dbm != null ? `${adapter.signal_dbm} dBm` : adapter.strength || "—"} />
          {adapter.band && <Row label="Band" value={adapter.band} />}
          {adapter.channel != null && <Row label="Channel" value={adapter.channel} />}
        </Details>
      )}
    </div>
  )
}

/** Wi-Fi: every adapter the Pi reports and what it is connected to. */
export function WifiRow({ status }: { status: PiStatus | null }) {
  const adapters = status?.wifi_adapters
  const connected = adapters ? adapters.some((adapter) => adapter.connected) : !!status?.wifi_ssid
  let below: ReactNode = null
  if (adapters?.length) {
    below = <div className="space-y-3">{adapters.map((adapter) => <AdapterDetails key={adapter.device} adapter={adapter} />)}</div>
  } else if (connected && status) {
    below = (
      <Details>
        <Row label="Network" value={status.wifi_ssid} />
        <Row label="IP" value={<span className="t-mono">{status.wifi_ip || "—"}</span>} />
        {status.wifi_strength && <Row label="Signal" value={status.wifi_strength} />}
      </Details>
    )
  }
  return (
    <SettingRow id="wifi" label="Wi-Fi" hint="Wi-Fi is configured during SD card imaging" below={below}>
      {/* Each adapter listed below says whether it is connected. */}
      {status && !adapters?.length && <Pill kind={connected ? "accent" : "slate"}>{connected ? "Connected" : "Not connected"}</Pill>}
    </SettingRow>
  )
}

type WifiPreference = "auto" | "usb" | "builtin" | "usb-live"

const PREFERENCE_OPTIONS: { value: WifiPreference; label: string }[] = [
  { value: "auto", label: "Automatic" },
  { value: "usb", label: "USB adapter" },
  { value: "builtin", label: "Internal Wi-Fi" },
  { value: "usb-live", label: "Both" },
]

/** The saved value as archiveloop reads it (aliases and unknown values included). */
function normalizeWifiPreference(value: string | undefined): WifiPreference {
  const v = (value ?? "").trim().replace(/^["']|["']$/g, "").toLowerCase()
  if (v === "usb") return "usb"
  if (v === "usb-live" || v === "usb-hot" || v === "both") return "usb-live"
  if (v === "builtin" || v === "built-in" || v === "internal") return "builtin"
  return "auto"
}

function mbps(bytesPerSecond: number): string {
  return `${(bytesPerSecond / 1_000_000).toFixed(1)} MB/s`
}

/** "Both": which adapter carries the traffic, the backup, and the last archive's links. */
function liveNotes(pref: WifiPreferenceStatus | undefined, links: ArchiveLinksStatus | undefined, adapters: Adapter[]): ReactNode[] {
  const notes: ReactNode[] = []
  if (!pref || pref.setting !== "usb-live" || pref.backup_mode !== "live") return notes
  const name = (device: string) => {
    const adapter = adapters.find((a) => a.device === device)
    return adapter ? `${adapterLabel(adapter)} (${device})` : device
  }
  if (pref.backup) {
    const traffic = pref.in_use ? name(pref.in_use) : "—"
    const backup = pref.backup_connected ? `${name(pref.backup)} connected` : `${name(pref.backup)} not connected`
    notes.push(<span key="live">Traffic: {traffic}. Backup: {backup}{pref.backup_connected && !pref.backup_healthy ? ", no working link" : ""}.</span>)
  }
  if (pref.failed_over) {
    notes.push(
      <span key="failover" className="text-amber-300">
        Traffic on the backup{sinceText(pref.failover_since ?? 0)}: {pref.failover_reason || "the USB adapter failed"}.
        {` It moves back after the USB adapter has worked for ${Math.round(pref.window_seconds / 60)} min.`}
      </span>,
    )
  }
  if (links) {
    let text: string
    if (links.links === 2) {
      text = `Last archive: both links, ${mbps(links.bps)}${links.single_bps ? ` (USB alone ${mbps(links.single_bps)})` : ""}`
    } else {
      text = `Last archive: one link${links.reason ? `: ${links.reason}` : ""}`
    }
    notes.push(<span key="links">{text}{sinceText(links.at)}.</span>)
  }
  return notes
}

function sinceText(unixSeconds: number): string {
  if (!unixSeconds) return ""
  const minutes = Math.max(0, Math.round((Date.now() / 1000 - unixSeconds) / 60))
  if (minutes < 1) return " (just now)"
  if (minutes < 120) return ` (${minutes} min ago)`
  return ` (${Math.round(minutes / 60)} h ago)`
}

/**
 * Which Wi-Fi adapter carries the Pi's connection when it has a USB adapter
 * and its own internal Wi-Fi. Shown on every Pi with Wi-Fi, so it can be set
 * while the USB adapter is unplugged or has dropped off USB (it applies once
 * both are present; with one adapter archiveloop leaves everything alone).
 */
export function WifiPreferenceRow({ status }: { status: PiStatus | null }) {
  const setting = useSetting("PREFERRED_WIFI_ADAPTER")
  const adapters = (status?.wifi_adapters ?? []).filter((adapter) => adapter.device !== "ap0")
  const saved = normalizeWifiPreference(setting.value)
  const kinds = new Set(adapters.map(adapterKind))
  const both = kinds.has("usb") && kinds.has("builtin")
  if (adapters.length === 0 && saved === "auto") return null

  const pref = status?.wifi_preference
  const notes: ReactNode[] = []
  // What carries the traffic: the default route archiveloop saw, which may
  // be Ethernet; without its report, the connected Wi-Fi adapter.
  const routed = pref?.in_use ? adapters.find((adapter) => adapter.device === pref.in_use) : undefined
  const live = saved === "usb-live" && pref?.setting === "usb-live" && pref.backup_mode === "live" && both
  if (live) {
    notes.push(...liveNotes(pref, status?.archive_links, adapters))
  } else if (routed) {
    notes.push(<span key="use">In use now: {adapterLabel(routed)} ({routed.device})</span>)
  } else if (pref?.in_use) {
    notes.push(<span key="use">In use now: {pref.in_use.startsWith("wl") ? pref.in_use : `Ethernet (${pref.in_use})`}</span>)
  } else {
    const connected = adapters.find((adapter) => adapter.connected)
    if (connected) notes.push(<span key="use">In use now: {adapterLabel(connected)} ({connected.device})</span>)
  }
  if (saved !== "auto" && saved !== "usb-live" && pref?.setting === saved && pref.backup_active && pref.reason && pref.in_use === pref.backup) {
    notes.push(
      <span key="backup" className="text-amber-300">
        Backup in use: {pref.reason}{sinceText(pref.since)}.
        {pref.preferred && ` It moves back after the ${pref.setting === "usb" ? "USB adapter" : "internal Wi-Fi"} has worked for ${Math.round(pref.window_seconds / 60)} min.`}
      </span>,
    )
  }
  if (saved !== "auto" && pref?.note && pref.note !== "only one Wi-Fi adapter") notes.push(<span key="note">{pref.note}.</span>)
  if (!both) {
    const missing = pref?.usb_missing && pref.usb_adapter ? ` The USB adapter was last seen on ${pref.usb_adapter} and is not on USB now.` : ""
    notes.push(
      <span key="one">
        Only one Wi-Fi adapter is present now.{missing} The setting applies when a USB adapter and the internal Wi-Fi are both there.
      </span>,
    )
  }
  if (both && saved === "auto") {
    notes.push(<span key="hint">Choose USB adapter to make it the main connection, with the internal Wi-Fi as backup.</span>)
  }
  const hint = saved === "auto" ? "Automatic: whichever adapter connects first"
    : saved === "usb-live" ? "Both stay connected: the internal Wi-Fi takes over within seconds and helps with archiving"
      : "The other adapter takes over only when this one is missing or cannot be brought back"

  return (
    <SettingRow id="wifi-preference" settingKey="PREFERRED_WIFI_ADAPTER" label="Preferred Wi-Fi adapter"
      hint={hint}
      below={notes.length > 0 && <div className="t-sm grid gap-0.5 text-slate-400">{notes}</div>}>
      <RowSegmented<WifiPreference> label="Preferred Wi-Fi adapter" options={PREFERENCE_OPTIONS} value={saved}
        disabled={!setting.ready} onChange={(next) => setting.set(next)} />
    </SettingRow>
  )
}

/** Ethernet: the link and its address. */
export function EthernetRow({ status }: { status: PiStatus | null }) {
  const connected = !!status?.ether_speed && status.ether_speed !== "Unknown!"
  return (
    <SettingRow id="ethernet" label="Ethernet"
      below={connected && status && (
        <Details>
          <Row label="IP" value={<span className="t-mono">{status.ether_ip || "—"}</span>} />
          <Row label="Link" value={status.ether_speed} />
        </Details>
      )}>
      {status && (connected
        ? <Pill kind="accent">{status.ether_speed}</Pill>
        : <span className="t-xs">Not connected</span>)}
    </SettingRow>
  )
}

/** A name the Pi can take: letters, digits and hyphens, no hyphen at either end. */
function validHostname(name: string): boolean {
  return /^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?$/.test(name)
}

/**
 * The name the Pi answers to on the network, as `<name>.local`. Saved when
 * the box is left, and the Pi takes the name at once, so this page then
 * lives at the new address.
 */
export function HostnameRow() {
  const hostname = useSetting("SENTRYUSB_HOSTNAME")
  const { hostnameError } = useConfigDraft()
  const [typing, setTyping] = useState<string | null>(null)
  /** The name this page just gave the Pi. */
  const [renamed, setRenamed] = useState<string | null>(null)
  const shown = typing ?? hostname.value
  const bad = typing !== null && typing !== "" && !validHostname(typing)

  function commit() {
    if (typing === null) return
    const next = typing.trim()
    setTyping(null)
    // An empty or invalid name is dropped: the box goes back to the saved one.
    if (!validHostname(next) || next === hostname.value) return
    hostname.set(next)
    setRenamed(next)
  }

  return (
    <SettingRow id="hostname" settingKey="SENTRYUSB_HOSTNAME" label="Device hostname"
      below={bad ? <RowError>Letters, numbers and hyphens only.</RowError>
        : renamed && renamed === hostname.saved && (hostnameError
          ? <RowError>Saved, but the Pi couldn’t take the name yet ({hostnameError}). Run setup to apply it.</RowError>
          :
          <p className="t-sm text-slate-600">
            Now at <a className="text-blue-400 hover:text-blue-300" href={`http://${renamed}.local`}>{renamed}.local</a>
          </p>)}>
      <span className="flex items-center gap-1.5 max-sm:w-full">
        <input type="text" aria-label="Device hostname" value={shown} placeholder="sentryusb" disabled={!hostname.ready}
          autoComplete="off" spellCheck={false} aria-invalid={bad || undefined}
          onChange={(event) => setTyping(event.target.value)} onBlur={commit}
          onKeyDown={(event) => { if (event.key === "Enter") event.currentTarget.blur() }}
          className={fieldClass(bad, "w-[160px] max-sm:min-w-0 max-sm:flex-1")} />
        <span className="t-xs">.local</span>
      </span>
    </SettingRow>
  )
}
