import { useEffect, useId, useRef, useState } from "react"
import { Link } from "react-router-dom"
import {
  AirIcon,
  BoltIcon,
  CardiologyIcon,
  ChevronRightIcon,
  DeviceThermostatIcon,
  DownloadIcon,
  HardDriveIcon,
  LanIcon,
  PhotoCameraIcon,
  ProgressActivityIcon,
  ScheduleIcon,
  ShieldIcon,
  TimerIcon,
  SpeedIcon,
  VitalSignsIcon,
  WarningIcon,
  WifiIcon,
  WifiOffIcon,
} from "@/components/icons"
import { settingsHref } from "@/lib/settings/areas"
import { DROPDOWN_OPTION, DROPDOWN_SURFACE, DROPDOWN_TRIGGER } from "@/components/ui/dropdownStyles"
import { useAppDialog } from "@/components/ui/useAppDialog"
import { api } from "@/lib/api"
import { responseError } from "@/lib/file-upload"
import { clockOrDay } from "@/lib/when"
import { CancelArchiveButton } from "@/components/dashboard/CancelArchiveButton"
import { ArchiveNowButton } from "@/components/settings/areas/footage/ArchiveNowButton"
import { archiveStateLines, type ArchiveStateLine } from "@/lib/archiveState"
import { useKeepAwake } from "@/hooks/useKeepAwake"
import { useAwayMode } from "@/hooks/useAwayMode"
import { useUpdateAvailable } from "@/hooks/useUpdateAvailable"
import { useWifiFirmware } from "@/hooks/useWifiFirmware"
import { useStorageHealth } from "@/hooks/useStorageHealth"
import { DriveHealthLine } from "@/components/storage/DriveHealth"
import { footageDrive, type DriveHealthInfo, type SmartTool } from "@/components/storage/diskHealth"
import { WifiFirmwareModal } from "@/components/dashboard/WifiFirmwareModal"
import { fetchCurrentCharge } from "@/api/charging"
import type { CurrentCharge } from "@/types/charging"
import type { PiStatus, DriveStats, StorageBreakdown, ArchiveCycle, ArchiveState, WorkProgress } from "@/lib/api"
import { wsClient } from "@/lib/ws"
import { formatUptime, formatBytes, formatTemp } from "@/lib/utils"
import { useUnits } from "@/lib/units"
import { CloudStatusBar } from "@/components/CloudStatusBar"
import {
  CarStatusCard,
  type CarStatusSample,
} from "@/components/dashboard/CarStatusCard"
import { StatusTile, Row, TileDivider } from "@/components/ui/StatusTile"
import { BannerStack, type BannerItem } from "@/components/ui/Banner"
import { Pill, LiveDot } from "@/components/ui/Pill"
import type { Halo } from "@/components/ui/StatusTile"
import type { TireHistoryResponse } from "@/components/dashboard/TirePressureCard"
import type { BleHealth } from "@/lib/bleHealth"

function getTempHalo(milliC: number): Halo {
  if (milliC <= 0) return "blue"
  if (milliC < 55000) return "accent"
  if (milliC < 70000) return "amber"
  return "red"
}

function getTempColor(milliC: number): string {
  if (milliC < 55000) return "oklch(0.82 0.18 150)"
  if (milliC < 70000) return "#fbbf24"
  return "#f87171"
}

/**
 * "Snapshots hold 261 GB (12); 434 GB free above the cleanup reserve." With
 * no snapshots only the free space: what is used then is filesystem
 * bookkeeping, not snapshots.
 */
function snapshotSpaceLine(health: PiStatus["storage_health"]): string | null {
  if (!health || !health.total_bytes || health.snapshot_bytes == null) return null
  const headroom = `${formatBytes(Math.max(0, health.free_bytes - health.reserve_bytes))} free above the cleanup reserve.`
  if (!health.snapshot_count) return headroom
  return `Snapshots hold ${formatBytes(health.snapshot_bytes)} (${health.snapshot_count}); ${headroom}`
}

function getStorageHalo(health: PiStatus["storage_health"]): Halo {
  if (health?.state === "fail") return "red"
  if (health?.state === "warn") return "amber"
  return "accent"
}

function formatThroughput(bps: number, state?: string): string {
  if (state === "sampling") return "Sampling…"
  if (state === "unavailable" || state === "disconnected") return "Unavailable"
  if (state === "stale") return "Waiting for sample"
  if (bps >= 1_000_000) return `${(bps / 1_000_000).toFixed(1)} Mbps`
  if (bps >= 1_000) return `${Math.round(bps / 1_000)} Kbps`
  return bps > 0 ? "< 1 Kbps" : "0 Mbps"
}

function getWifiStrengthBars(strength: string): number {
  if (!strength) return 0
  const parts = strength.split("/")
  if (parts.length !== 2) return 0
  const ratio = parseInt(parts[0]) / parseInt(parts[1])
  if (ratio > 0.75) return 4
  if (ratio > 0.5) return 3
  if (ratio > 0.25) return 2
  return 1
}

// Mini 4-bar signal indicator. Filled bars get the tile's accent colour;
// the rest are a muted slate so the gauge reads at a glance.
function WifiBars({ bars }: { bars: number }) {
  return (
    <span className="inline-flex items-end gap-[2px] align-middle" aria-label={`${bars}/4 bars`}>
      {[1, 2, 3, 4].map((n) => (
        <span
          key={n}
          className={n <= bars ? "bg-emerald-400" : "bg-slate-700"}
          style={{ width: 3, height: 3 + n * 2, borderRadius: 1 }}
        />
      ))}
    </span>
  )
}

interface ProcessProgress {
  current: number
  total: number
  etaSeconds?: number | null
  etaState?: string
  sampledAt?: number
  /** Bytes still to copy (archiving only). */
  bytesRemaining?: number | null
}

/** A size still to copy: "8.4 GB", "640 MB". */
function sizeLeft(bytes: number): string {
  const gb = bytes / (1024 * 1024 * 1024)
  if (gb >= 100) return `${Math.round(gb)} GB`
  if (gb >= 1) return `${gb.toFixed(1)} GB`
  return `${Math.max(1, Math.round(bytes / (1024 * 1024)))} MB`
}

/** The time estimate, with the size left after it while there is one. */
function archiveEstimate(progress: ProcessProgress): string {
  const estimate = progressEstimate(progress)
  const stale = progress.sampledAt != null && Date.now() / 1000 - progress.sampledAt > 45
  const bytes = progress.bytesRemaining
  if (stale || bytes == null || !Number.isFinite(bytes) || bytes <= 0) return estimate
  return `${estimate} · ${sizeLeft(bytes)} left`
}

function progressEstimate(progress: ProcessProgress): string {
  if (progress.sampledAt && Date.now() / 1000 - progress.sampledAt > 45) return "Waiting for update"
  if (progress.etaState === "stalled") return "Waiting for progress"
  if (progress.etaState === "finalizing" || progress.etaState === "complete") return "Finishing this phase…"
  const seconds = progress.etaSeconds
  if (seconds == null || !Number.isFinite(seconds)) return progress.etaState === "estimating" ? "Estimating…" : "Estimate unavailable"
  if (seconds < 60) return "Less than a minute remaining"
  if (seconds < 3600) return `About ${Math.round(seconds / 60)} min remaining`
  return `About ${(seconds / 3600).toFixed(1)} h remaining`
}

// The Pi gave no status since this page opened: why that can be, and that the
// page goes on asking (every 2 seconds) by itself.
function NoAnswer({ answered, at }: { answered: boolean; at: number }) {
  const [now, setNow] = useState(() => Date.now())
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now()), 1000)
    return () => clearInterval(timer)
  }, [])
  return (
    <div role="status" className="glass-card flex flex-col items-center gap-2 px-5 py-10 text-center">
      <WifiOffIcon className="mb-1 h-10 w-10 text-slate-500" />
      <p className="text-base font-medium text-slate-200">{answered ? "The Pi answered with an error" : "Can't reach the Pi"}</p>
      <p className="max-w-sm text-sm text-slate-400">
        {answered
          ? <>It is on, but could not say how it is doing. <Link to="/logs" className="text-blue-400 hover:text-blue-300">Open Logs</Link></>
          : "It may be starting (this can take a few minutes), out of Wi-Fi range or without power. Check that this device is on the same network."}
      </p>
      <p className="mt-2 flex items-center gap-1.5 text-xs tabular-nums text-slate-500" aria-live="off">
        <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" />
        Trying again by itself, last try {Math.max(0, Math.round((now - at) / 1000))} s ago
      </p>
    </div>
  )
}

export default function Dashboard() {
  const [status, setStatus] = useState<PiStatus | null>(null)
  const [error, setError] = useState<{ answered: boolean; at: number } | null>(null)
  const [holdError, setHoldError] = useState<string | null>(null)
  const [releasing, setReleasing] = useState(false)
  const { dialog: holdDialog, confirm: confirmHold } = useAppDialog()
  const [lastUpdated, setLastUpdated] = useState<number | null>(null)
  const [uptime, setUptime] = useState(0)
  const [driveStats, setDriveStats] = useState<DriveStats | null>(null)
  const [storageBreakdown, setStorageBreakdown] =
    useState<StorageBreakdown | null>(null)
  const [archiveProgress, setArchiveProgress] = useState<ProcessProgress | null>(null)
  const [archiveCycle, setArchiveCycle] = useState<ArchiveCycle | null>(null)
  const [archiveState, setArchiveState] = useState<ArchiveState | null>(null)
  const [work, setWork] = useState<WorkProgress | null>(null)
  const [processing, setProcessing] = useState(false)
  const [processProgress, setProcessProgress] = useState<ProcessProgress | null>(null)
  // Units come from the shared store — coherent defaults and live-synced with
  // the Settings → Display & Units controls. systemTempF is the independent
  // System-tile CPU unit; tempF/km drive the dashboard temps and distances.
  const { tempF: useFahrenheit, systemTempF: systemUseFahrenheit, km: metric } = useUnits()
  const [rtcWarning, setRtcWarning] = useState<string | null>(null)
  // null = still probing, then either the response or `{points: []}`.
  // The card stays unmounted until points.length > 0, so vendor-charts
  // never loads for users without Tesla BLE telemetry.
  const [tireHistory, setTireHistory] = useState<TireHistoryResponse | null>(null)
  // Latest BLE-derived car-state snapshot for the CarStatusCard.
  // Polled at 30s — the BLE sampler itself runs once a minute while
  // parked + awake, so anything faster on the UI side is wasted.
  const [carStatusSample, setCarStatusSample] = useState<CarStatusSample | null>(null)
  const [bleHealth, setBleHealth] = useState<BleHealth | null>(null)
  const [bleHealthConfigured, setBleHealthConfigured] = useState(false)
  // Live charge status for the CarStatusCard battery chip.
  const [currentCharge, setCurrentCharge] = useState<CurrentCharge | null>(null)
  const latestDriveEnd = driveStats?.latest_drive_end ?? null
  const [activeChimeName, setActiveChimeName] = useState<string | null>(null)

  const updateInfo = useUpdateAvailable()
  const wifiFirmware = useWifiFirmware()
  const storageHealth = useStorageHealth()
  const [wifiFwOpen, setWifiFwOpen] = useState(false)
  const { status: awayStatus } = useAwayMode()
  const { mode: keepAwakeMode } = useKeepAwake()

  useEffect(() => {
    let mounted = true
    const controller = new AbortController()
    const pending = new Set<string>()
    let processEventVersion = 0
    async function withDeadline<T>(read: (signal: AbortSignal) => Promise<T>): Promise<T> {
      const request = new AbortController()
      const abort = () => request.abort()
      controller.signal.addEventListener("abort", abort, { once: true })
      const timeout = setTimeout(abort, 15_000)
      try { return await read(request.signal) }
      finally {
        clearTimeout(timeout)
        controller.signal.removeEventListener("abort", abort)
      }
    }
    const pollFetch = (url: string) => withDeadline(signal => fetch(url, { signal }))

    async function fetchStatus() {
      if (pending.has("status")) return
      pending.add("status")
      try {
        const data = await withDeadline(api.getStatus)
        if (!mounted) return
        setStatus(data)
        setLastUpdated(Date.now())
        setUptime(parseFloat(data.uptime))
        setError(null)
      } catch (e) {
        // `request` in lib/api names an error the Pi answered with; anything else is no answer.
        if (mounted) setError({ answered: e instanceof Error && e.message.startsWith("API error"), at: Date.now() })
      } finally { pending.delete("status") }
    }

    async function fetchDriveStats() {
      if (pending.has("stats")) return
      pending.add("stats")
      const eventVersion = processEventVersion
      try {
        const [stats, progress] = await Promise.allSettled([
          withDeadline(api.getDriveStats), withDeadline(api.getDriveStatus),
        ])
        if (!mounted) return
        if (stats.status === "fulfilled") setDriveStats(stats.value)
        if (progress.status !== "fulfilled") return
        const driveStatus = progress.value
        setArchiveCycle(driveStatus.archive_cycle ?? null)
        setArchiveState(driveStatus.archive_state ?? null)
        setWork(driveStatus.work ?? null)
        if (eventVersion === processEventVersion) {
          setProcessing(driveStatus.running)
          setProcessProgress(driveStatus.running && (driveStatus.process_total ?? 0) > 0 ? {
            current: driveStatus.process_current ?? 0, total: driveStatus.process_total!,
            etaSeconds: driveStatus.process_eta_seconds, etaState: driveStatus.process_eta_state,
            sampledAt: driveStatus.process_sampled_at,
          } : null)
        }
        setArchiveProgress(driveStatus.phase === "archiving" && driveStatus.total != null ? {
          current: driveStatus.current ?? 0, total: driveStatus.total,
          etaSeconds: driveStatus.eta_seconds, etaState: driveStatus.eta_state, sampledAt: driveStatus.sampled_at,
          bytesRemaining: driveStatus.bytes_remaining,
        } : null)
      } finally { pending.delete("stats") }
    }

    async function fetchStorageBreakdown() {
      if (pending.has("storage")) return
      pending.add("storage")
      try {
        const data = await withDeadline(api.getStorageBreakdown)
        if (mounted) setStorageBreakdown(data)
      } catch {
        /* non-critical */
      } finally { pending.delete("storage") }
    }

    fetchStatus()
    fetchDriveStats()
    fetchStorageBreakdown()

    pollFetch("/api/system/rtc-status")
      .then((r) => r.json())
      .then((rtc) => {
        if (mounted && rtc.is_pi5 && !rtc.rtc_healthy && rtc.battery_warning) {
          setRtcWarning(rtc.battery_warning)
        }
      })
      .catch(() => {})

    // Tire history: probe once at mount. The card only mounts (and
    // pulls in recharts) when the response has samples. Empty
    // response = the user hasn't paired BLE telemetry; we just hide
    // the card to keep the dashboard clean.
    pollFetch("/api/telemetry/tire-history?days=30")
      .then((r) => (r.ok ? r.json() : { points: [], days: 30 }))
      .then((d: TireHistoryResponse) => { if (mounted) setTireHistory(d) })
      .catch(() => { if (mounted) setTireHistory({ points: [], days: 30 }) })

    // Latest BLE sample drives the CarStatusCard's battery + temps +
    // tire-health summary. Hide-on-error since this is purely an
    // overview tile; the user can still pair BLE from Settings.
    async function fetchCarStatusSample() {
      if (pending.has("car")) return
      pending.add("car")
      try {
        const [sampleRes, healthRes] = await Promise.all([
          pollFetch("/api/system/ble-latest-sample"),
          pollFetch("/api/system/ble-connected"),
        ])
        if (!mounted) return
        if (healthRes.ok) {
          const d = (await healthRes.json()) as {
            configured?: boolean
            health?: BleHealth
          }
          if (mounted) setBleHealthConfigured(Boolean(d.configured))
          if (mounted) setBleHealth(d.health ?? null)
        } else if (mounted) {
          setBleHealthConfigured(false)
          setBleHealth(null)
        }
        if (sampleRes.ok) {
          const d = (await sampleRes.json()) as CarStatusSample
          if (mounted) setCarStatusSample(d)
        } else if (mounted) {
          setCarStatusSample(null)
        }
      } catch {
        if (mounted) {
          setBleHealthConfigured(false)
          setBleHealth(null)
          setCarStatusSample(null)
        }
      } finally { pending.delete("car") }
    }

    async function fetchActiveChime() {
      if (pending.has("chime")) return
      pending.add("chime")
      try {
        const res = await pollFetch("/api/lockchime/list")
        if (!res.ok) return
        const d = (await res.json()) as {
          active_set?: boolean
          active_name?: string
        }
        if (!mounted) return
        setActiveChimeName(d.active_set && d.active_name ? d.active_name : null)
      } catch {
        /* non-critical */
      } finally { pending.delete("chime") }
    }

    async function fetchChargeStatus() {
      if (pending.has("charge")) return
      pending.add("charge")
      try {
        const c = await withDeadline(fetchCurrentCharge)
        if (mounted) setCurrentCharge(c)
      } catch {
        // Keep the last observed car state through short reconnects.
      } finally { pending.delete("charge") }
    }

    fetchCarStatusSample()
    fetchActiveChime()
    fetchChargeStatus()
    // Pause every poller while the tab is hidden (phone in a pocket, a
    // backgrounded tab) so the dashboard stops hitting the Pi every 1-2s
    // and draining the phone battery for data nobody's looking at. The
    // `visibilitychange` handler below refreshes immediately on return so
    // the tiles don't sit stale waiting for the next tick.
    const carStatusInterval = setInterval(() => {
      if (!document.hidden) fetchCarStatusSample()
    }, 30_000)
    const chargeInterval = setInterval(() => {
      if (!document.hidden) fetchChargeStatus()
    }, 30_000)
    const chimeInterval = setInterval(() => {
      if (!document.hidden) fetchActiveChime()
    }, 300_000)

    // Status drives the live-tile values (CPU, mem, temp). 2s is fast
    // enough that a glance still feels real-time and halves the
    // server hits vs the previous 1s cadence. The uptime tile uses a
    // separate local 1s interval below so the seconds counter still
    // advances smoothly between server polls.
    const statusInterval = setInterval(() => {
      if (!document.hidden) fetchStatus()
    }, 2000)
    const statsInterval = setInterval(() => {
      if (!document.hidden) fetchDriveStats()
    }, 5000)
    const storageInterval = setInterval(() => {
      if (!document.hidden) fetchStorageBreakdown()
    }, 10000)
    // Local-only counter, but still skip it while hidden so React isn't
    // re-rendering the dashboard once a second for a backgrounded tab.
    const uptimeInterval = setInterval(() => {
      if (!document.hidden) setUptime((p) => p + 1)
    }, 1000)

    // Snap the live tiles back to current the moment the tab is shown
    // again, rather than waiting up to 30s for the slow intervals.
    const onVisible = () => {
      if (document.hidden) return
      fetchStatus()
      fetchDriveStats()
      fetchStorageBreakdown()
      fetchCarStatusSample()
      fetchChargeStatus()
    }
    document.addEventListener("visibilitychange", onVisible)

    const unsubscribe = wsClient.subscribe("drive_process", (data) => {
      if (!mounted) return
      processEventVersion++
      const msg = data as { status: string; current?: number; processed?: number; total?: number; eta_seconds?: number | null; eta_state?: string; sampled_at?: number }
      if (msg.status === "started") {
        setProcessing(true)
        setProcessProgress(null)
      } else if (
        msg.status === "progress" &&
        (msg.current !== undefined || msg.processed !== undefined) &&
        msg.total !== undefined
      ) {
        setProcessing(true)
        setProcessProgress({ current: msg.current ?? msg.processed ?? 0, total: msg.total, etaSeconds: msg.eta_seconds, etaState: msg.eta_state, sampledAt: msg.sampled_at })
      } else if (msg.status === "complete" || msg.status === "error" || msg.status === "cancelled") {
        setProcessing(false)
        setProcessProgress(null)
        fetchDriveStats()
      }
    })

    return () => {
      mounted = false
      controller.abort()
      clearInterval(statusInterval)
      clearInterval(statsInterval)
      clearInterval(storageInterval)
      clearInterval(uptimeInterval)
      clearInterval(carStatusInterval)
      clearInterval(chargeInterval)
      clearInterval(chimeInterval)
      document.removeEventListener("visibilitychange", onVisible)
      unsubscribe()
    }
  }, [])

  async function releaseSentryHold() {
    if (!await confirmHold({
      title: "Release the Sentry hold?",
      message: "Sentry Mode is not turned on right away. Keep-awake turns it back on the next time it starts, not during one already running.",
      confirmLabel: "Release",
    })) return
    setReleasing(true)
    setHoldError(null)
    try {
      const response = await fetch("/api/carlink/sentry-hold/release", {
        method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ confirm: true }),
      })
      if (!response.ok) throw new Error(await responseError(response, "Could not release it"))
      setStatus((old) => (old ? { ...old, sentry_hold: undefined } : old))
    } catch (e) {
      setHoldError(e instanceof Error ? e.message : "Could not reach the Pi. Try again.")
    }
    setReleasing(false)
  }

  if (error && !status) {
    return (
      <div className="space-y-4">
        <h1 className="text-2xl font-bold text-slate-100">Dashboard</h1>
        <NoAnswer answered={error.answered} at={error.at} />
      </div>
    )
  }

  if (!status) {
    return (
      <div className="space-y-4">
        <h1 className="text-2xl font-bold text-slate-100">Dashboard</h1>
        <div className="tile-grid">
          {[...Array(4)].map((_, i) => (
            <div key={i} className="glass-card h-32 animate-pulse" />
          ))}
        </div>
      </div>
    )
  }

  // Build banner stack — priority sorted (warn > update).
  const banners: BannerItem[] = []
  if (rtcWarning) {
    banners.push({
      id: "rtc",
      kind: "warn",
      icon: <WarningIcon className="h-4 w-4" />,
      title: "RTC Battery Warning",
      sub: rtcWarning,
    })
  }
  if (storageHealth.monitor && storageHealth.monitor.state !== "ok") {
    // The footage drive is failing or has shut down: the car may have no USB
    // drive. Shown until it's dismissed or the Pi restarts healthy.
    const failed = storageHealth.monitor.state === "failed"
    banners.push({
      id: "storage-health",
      kind: failed ? "error" : "warn",
      icon: <HardDriveIcon className="h-4 w-4" />,
      title: failed ? "Footage drive failed: the car has no USB drive" : "Footage drive reported errors",
      sub: failed
        ? `${storageHealth.monitor.reason ?? "XFS shut the drive down"}. Reboot the Pi; if the drive doesn't come back, use Repair Storage.`
        : `${storageHealth.monitor.reason ?? "Errors on the footage drive"}. It's still recording, but the drive may be failing.`,
      action: (
        <div className="flex shrink-0 gap-2">
          <Link to={settingsHref({ area: "footage", row: "repair-storage" })} className="action-chip action-chip--accent">
            Details <ChevronRightIcon className="h-3.5 w-3.5" />
          </Link>
          <button onClick={storageHealth.dismiss} className="action-chip">
            Dismiss
          </button>
        </div>
      ),
    })
  }
  if (status.sentry_hold) {
    const since = status.sentry_hold.since_ms
    banners.push({
      id: "sentry-hold",
      kind: "info",
      icon: <ShieldIcon className="h-4 w-4" />,
      title: `Sentry Mode is held off by Sentry Mate${since ? ` since ${clockOrDay(since)}` : ""}`,
      sub: (
        <>
          It stays off until Sentry Mate turns it on, the car leaves Park, or you release it.
          {holdError && <span role="alert" className="block text-red-300">{holdError}</span>}
        </>
      ),
      action: (
        <button onClick={() => void releaseSentryHold()} disabled={releasing} className="action-chip shrink-0">
          {releasing ? "Releasing…" : "Release"}
        </button>
      ),
    })
  }
  if (wifiFirmware.installing) {
    // Progress has to be reachable even if the modal was closed, otherwise a
    // user who dismissed it assumes the update finished.
    banners.push({
      id: "wifi-firmware-running",
      kind: "info",
      icon: <WifiIcon className="h-4 w-4" />,
      title: `Updating Wi-Fi firmware… ${wifiFirmware.status?.install?.progress ?? 0}%`,
      sub: wifiFirmware.status?.install?.message || "Working…",
      action: (
        <button
          onClick={() => setWifiFwOpen(true)}
          className="action-chip action-chip--accent shrink-0"
        >
          View <ChevronRightIcon className="h-3.5 w-3.5" />
        </button>
      ),
    })
  }
  if (wifiFirmware.offerRevert) {
    banners.push({
      id: "wifi-firmware-revert",
      kind: "info",
      icon: <WifiIcon className="h-4 w-4" />,
      title: `Wi-Fi firmware updated to ${wifiFirmware.status?.target_version ?? ""}`,
      // Only ask for a restart while one is genuinely outstanding.
      sub: wifiFirmware.status?.reboot_pending
        ? "Reboot to finish. Reloading the radio in place can leave Wi-Fi slower than normal until the Pi restarts."
        : "You can put the previous firmware back if anything looks wrong.",
      action: (
        <div className="flex shrink-0 gap-2">
          <button onClick={() => setWifiFwOpen(true)} className="action-chip">
            {wifiFirmware.status?.reboot_pending ? "Finish" : "Revert"}
          </button>
          <button onClick={wifiFirmware.dismissRevert} className="action-chip">
            Dismiss
          </button>
        </div>
      ),
    })
  }
  if (wifiFirmware.show) {
    // Stronger wording when the fault's fingerprint is actually in this
    // device's kernel log, rather than a generic "you might hit this".
    const seen = wifiFirmware.status?.symptom_detected
    banners.push({
      id: "wifi-firmware",
      kind: "warn",
      icon: <WifiIcon className="h-4 w-4" />,
      title: seen
        ? "Wi-Fi firmware issue detected"
        : "Wi-Fi firmware update available",
      sub: seen
        ? "This Pi hit the Wi-Fi fault that slows archiving and breaks Bluetooth keep-awake."
        : "A newer Broadcom firmware fixes slow archiving and Bluetooth drop-outs.",
      action: (
        <button
          onClick={() => setWifiFwOpen(true)}
          className="action-chip action-chip--accent shrink-0"
        >
          Review <ChevronRightIcon className="h-3.5 w-3.5" />
        </button>
      ),
    })
  }
  if (updateInfo.available) {
    banners.push({
      id: "update",
      kind: "update",
      icon: <DownloadIcon className="h-4 w-4" />,
      title: `Update Available${
        updateInfo.latestVersion ? `: ${updateInfo.latestVersion}` : ""
      }`,
      sub: "Go to Settings to install",
      action: (
        <Link
          to="/settings?area=updates"
          className="action-chip action-chip--accent shrink-0"
        >
          Install <ChevronRightIcon className="h-3.5 w-3.5" />
        </Link>
      ),
    })
  }

  const isAwayActive = awayStatus.state === "active"

  return (
    <div className="space-y-3">
      <div>
        <h1 className="text-2xl font-bold text-slate-100">Dashboard</h1>
        <p className="mt-0.5 text-sm text-slate-500">System overview and status</p>
      </div>

      {error && (
        <div role="status" className="rounded-xl border border-amber-500/20 bg-amber-500/10 px-4 py-3 text-sm text-amber-200">
          Reconnecting · showing the last update{lastUpdated ? ` from ${new Date(lastUpdated).toLocaleTimeString()}` : ""}
        </div>
      )}
      <BannerStack banners={banners} />
      {holdDialog}

      {wifiFwOpen && wifiFirmware.status && (
        <WifiFirmwareModal
          status={wifiFirmware.status}
          onClose={() => setWifiFwOpen(false)}
          onRefresh={wifiFirmware.refresh}
        />
      )}

      <CloudStatusBar />

      <ActivityTile driveStats={driveStats} archiveCycle={archiveCycle} archiveProgress={archiveProgress}
        processProgress={processProgress} processing={processing} work={work} archiveState={archiveState} metric={metric} status={status} />

      <div className="dashboard-status-grid grid items-stretch gap-3 md:grid-cols-2 xl:grid-cols-3">
        <SystemTile status={status} uptime={uptime} useFahrenheit={systemUseFahrenheit} keepAwakeIdle={keepAwakeMode === ""} />
        <NetworkTile status={status} />
        <StorageTile status={status} breakdown={storageBreakdown} drive={footageDrive(storageHealth.disk)} tool={storageHealth.disk?.tool} />
        {isAwayActive && <AwayModeTile />}
      </div>

      {(carStatusSample?.ts != null ||
        currentCharge?.soc != null ||
        (bleHealthConfigured && bleHealth != null)) && (
        <CarStatusCard
          sample={carStatusSample}
          bleHealth={bleHealth}
          latestDriveEnd={latestDriveEnd}
          tireHistory={tireHistory ?? undefined}
          useFahrenheit={useFahrenheit}
          metric={metric}
          currentCharge={currentCharge}
          lockChimeName={activeChimeName}
        />
      )}
    </div>
  )
}

// ─── Tiles ──────────────────────────────────────────────────────────────────

/** Amber from 75% busy, red from 90%; plain below. */
function getCpuUsageColor(percent: number): string | undefined {
  if (percent >= 90) return "#f87171"
  if (percent >= 75) return "#fbbf24"
  return undefined
}

/** Amber from 70% busy, red from 90%; plain below. */
function getDiskBusyColor(percent: number): string | undefined {
  if (percent >= 90) return "#f87171"
  if (percent >= 70) return "#fbbf24"
  return undefined
}

/** Disk rates are bytes/s (decimal units), unlike network rates in bits/s. */
function formatDiskRate(bytesPerSec: number): string {
  if (bytesPerSec >= 1_000_000_000) return `${(bytesPerSec / 1_000_000_000).toFixed(1)} GB/s`
  if (bytesPerSec >= 1_000_000) return `${(bytesPerSec / 1_000_000).toFixed(1)} MB/s`
  if (bytesPerSec >= 1_000) return `${Math.round(bytesPerSec / 1_000)} KB/s`
  return bytesPerSec > 0 ? "< 1 KB/s" : "0 MB/s"
}

function StorageActivity({ io }: { io: NonNullable<PiStatus["disk_io"]> }) {
  const busy = Number.isFinite(io.busy_percent) ? io.busy_percent : 0
  const totals = `Since boot: ${formatBytes(io.read_total_bytes)} read, ${formatBytes(io.write_total_bytes)} written`
  return (
    <div title={`${io.device} · ${totals}`} aria-label="Storage activity">
      <Row
        icon={<HardDriveIcon className="h-3.5 w-3.5" />}
        label="Storage"
        value={`${Math.round(busy)}% busy`}
        valueColor={getDiskBusyColor(busy)}
      />
      <div className="flex flex-wrap gap-x-4 gap-y-1 py-1 text-xs tabular-nums">
        <span className="text-emerald-400">↓ {formatDiskRate(io.read_bps)} read</span>
        <span className="text-sky-400">↑ {formatDiskRate(io.write_bps)} write</span>
        <span className="text-slate-500">{io.device}</span>
      </div>
    </div>
  )
}

function SystemTile({
  status,
  uptime,
  useFahrenheit,
  keepAwakeIdle,
}: {
  status: PiStatus
  uptime: number
  useFahrenheit: boolean
  keepAwakeIdle: boolean
}) {
  const cpuTemp = parseInt(status.cpu_temp)
  const cpuPercent = status.cpu_percent
  const supplyVoltage = status.supply_voltage
  const boardAmps = status.board_amps
  return (
    <StatusTile
      icon={<VitalSignsIcon className="h-4 w-4" />}
      halo={getTempHalo(cpuTemp)}
      title="System"
    >
      <Row
        icon={<ScheduleIcon className="h-3.5 w-3.5" />}
        label="Uptime"
        value={formatUptime(uptime)}
      />
      <Row
        icon={<DeviceThermostatIcon className="h-3.5 w-3.5" />}
        label="CPU"
        value={cpuTemp > 0 ? formatTemp(cpuTemp, useFahrenheit) : "N/A"}
        valueColor={cpuTemp > 0 ? getTempColor(cpuTemp) : undefined}
      />
      {typeof cpuPercent === "number" && Number.isFinite(cpuPercent) && (
        <Row
          icon={<SpeedIcon className="h-3.5 w-3.5" />}
          label="CPU usage"
          value={`${Math.round(cpuPercent)}%`}
          valueColor={getCpuUsageColor(cpuPercent)}
        />
      )}
      {status.disk_io && <StorageActivity io={status.disk_io} />}
      {status.fan_speed && (
        <Row
          icon={<AirIcon className="h-3.5 w-3.5" />}
          label="Fan"
          value={`${status.fan_speed} RPM`}
        />
      )}
      {typeof supplyVoltage === "number" && Number.isFinite(supplyVoltage) && supplyVoltage > 0 && (
        <Row
          icon={<BoltIcon className="h-3.5 w-3.5" />}
          label="5V supply"
          value={`${supplyVoltage.toFixed(2)} V`}
        />
      )}
      {typeof boardAmps === "number" && Number.isFinite(boardAmps) && boardAmps > 0 && (
        <Row
          icon={<BoltIcon className="h-3.5 w-3.5" />}
          label="Pi draws, without USB"
          value={`about ${boardAmps.toFixed(2)} A`}
        />
      )}
      {/* Three-state: "Connected" needs the host link up ("configured"),
          not just the gadget bound in configfs — a bound gadget with a
          dead link is exactly how the car shows an X while the old
          two-state pill stayed green. udc_state is absent on older
          backends; treat absent as link-unknown and keep the old view.
          Label and color derive from ONE state value so they can't drift. */}
      <Row
        icon={<HardDriveIcon className="h-3.5 w-3.5" />}
        label="USB Drives"
        {...(() => {
          const drivesState =
            status.drives_active !== "yes"
              ? "disconnected"
              : status.udc_state && status.udc_state !== "configured"
                ? "no-link"
                : "connected"
          const pill = {
            disconnected: { value: "Disconnected", valueColor: "#fbbf24" },
            "no-link": { value: "Waiting for car", valueColor: "#94a3b8" },
            connected: { value: "Connected", valueColor: "oklch(0.82 0.18 150)" },
          } as const
          return pill[drivesState]
        })()}
      />
      {keepAwakeIdle && (
        <Row
          icon={<CardiologyIcon className="h-3.5 w-3.5" />}
          label="Web app keep-awake"
          value={
            <Link
              to="/settings?area=car"
              className="text-slate-300 underline decoration-white/30 underline-offset-2 hover:text-slate-100"
            >
              Off
            </Link>
          }
        />
      )}
    </StatusTile>
  )
}

function NetworkTile({ status }: { status: PiStatus }) {
  const adapters = status.wifi_adapters
  const haveWifi = adapters ? adapters.some(adapter => adapter.connected) : !!status.wifi_ssid
  const haveEth = !!status.ether_ip || (!!status.ether_speed && status.ether_speed !== "Unknown!")
  const rates = (kind: "wifi" | "ether") => (
    <div className="flex flex-wrap gap-x-4 gap-y-1 py-1 text-xs tabular-nums">
      <span className="text-emerald-400">↓ {formatThroughput(status[`${kind}_rx_bps`] ?? 0, status[`${kind}_rate_state`])}</span>
      <span className="text-sky-400">↑ {formatThroughput(status[`${kind}_tx_bps`] ?? 0, status[`${kind}_rate_state`])}</span>
    </div>
  )
  return (
    <StatusTile icon={haveWifi || haveEth ? <WifiIcon className="h-4 w-4" /> : <WifiOffIcon className="h-4 w-4" />} halo={haveWifi || haveEth ? "accent" : "amber"} title="Network">
      {adapters ? adapters.map(adapter => (
        <div key={adapter.device} className="py-1">
          <Row icon={<WifiIcon className="h-3.5 w-3.5" />} label={`${adapter.ssid || "Wi-Fi"} (${adapter.device})`} sub={adapter.connected ? <WifiBars bars={getWifiStrengthBars(adapter.strength)} /> : "Not connected"} />
          {adapter.connected && <>
            <div className="flex flex-wrap gap-x-4 gap-y-1 py-1 text-xs tabular-nums">
              <span className="text-emerald-400">↓ {formatThroughput(adapter.rx_bps, adapter.rate_state)}</span>
              <span className="text-sky-400">↑ {formatThroughput(adapter.tx_bps, adapter.rate_state)}</span>
            </div>
          </>}
        </div>
      )) : <>
        <Row icon={<WifiIcon className="h-3.5 w-3.5" />} label={status.wifi_ssid || "Wi-Fi"} sub={haveWifi ? <WifiBars bars={getWifiStrengthBars(status.wifi_strength)} /> : "Not connected"} />
        {haveWifi && rates("wifi")}
      </>}
      <Row icon={<LanIcon className="h-3.5 w-3.5" />} label="Ethernet" sub={haveEth ? "Connected" : "Not connected"} />
      {haveEth && rates("ether")}
      {(haveWifi || haveEth) && (
        <details className="group text-xs text-slate-400">
          <summary className="flex cursor-pointer list-none items-center gap-1.5 py-2 [&::-webkit-details-marker]:hidden">
            <ChevronRightIcon className="h-3.5 w-3.5 shrink-0 transition-transform group-open:rotate-90" />
            Connection details
          </summary>
          {adapters?.filter(adapter => adapter.connected).map(adapter => (
            <div key={adapter.device} className="py-1">
              <Row label={`Wi-Fi address (${adapter.device})`} value={adapter.ip || "Unavailable"} />
              {adapter.signal_dbm != null && <Row label={`Signal (${adapter.device})`} value={`${adapter.signal_dbm} dBm`} />}
              <Row label={`Band (${adapter.device})`} value={adapter.band || "Unavailable"} />
              <Row label={`Channel (${adapter.device})`} value={adapter.channel != null ? String(adapter.channel) : "Unavailable"} />
              <Row label={`RX link speed (${adapter.device})`} value={adapter.link_rx_mbps != null ? `${adapter.link_rx_mbps} Mbit/s` : "Unavailable"} />
              <Row label={`TX link speed (${adapter.device})`} value={adapter.link_tx_mbps != null ? `${adapter.link_tx_mbps} Mbit/s` : "Unavailable"} />
              {adapter.freq && <Row label={`Frequency (${adapter.device})`} value={`${Number(adapter.freq) / 1_000_000} MHz`} />}
            </div>
          ))}
          {haveWifi && !adapters && <>
            <Row label="Wi-Fi address" value={status.wifi_ip || "Unavailable"} />
            {status.wifi_signal_dbm != null && <Row label="Signal" value={`${status.wifi_signal_dbm} dBm`} />}
          </>}
          {haveEth && <>
            <Row label="Ethernet address" value={status.ether_ip || "Unavailable"} />
            <Row label="Link speed" value={status.ether_speed || "Unavailable"} />
          </>}
        </details>
      )}
    </StatusTile>
  )
}

/** Removable USB drive mode: a bar per drive, and which one the car is on. */
function StoreBars({ stores }: { stores: NonNullable<StorageBreakdown["stores"]> }) {
  return (
    <div className="mt-2 space-y-1.5">
      {stores.map((s) => {
        const used = s.total_space - s.free_space
        return (
          <div key={s.store}>
            <p className="flex justify-between gap-2 text-[10px] text-slate-400">
              <span>
                {s.store === "usb" ? "USB drive" : "SD card"}
                {s.active && <span className="ml-1 text-emerald-300">· car records here</span>}
              </span>
              <span>{s.mounted && s.total_space > 0 ? `${formatBytes(used)} / ${formatBytes(s.total_space)}` : "away"}</span>
            </p>
            {s.mounted && s.total_space > 0 && (
              <div className="bar"><div className="bg-blue-400" style={{ width: `${(used / s.total_space) * 100}%` }} /></div>
            )}
          </div>
        )
      })}
    </div>
  )
}

/** The car's downloads, one slice per service (Tidal first today). */
const DOWNLOAD_COLORS = ["#14b8a6", "#84cc16", "#f97316", "#e11d48"]

function StorageTile({
  status,
  breakdown,
  drive,
  tool,
}: {
  status: PiStatus
  breakdown: StorageBreakdown | null
  /** The footage drive's health percentage, once checked. */
  drive: DriveHealthInfo | null
  /** smartmontools' install state, for a drive that needs it. */
  tool?: SmartTool
}) {
  const totalSpace = parseInt(status.total_space)
  const freeSpace = parseInt(status.free_space)
  const usedSpace = totalSpace - freeSpace
  const usedPct = totalSpace > 0 ? (usedSpace / totalSpace) * 100 : 0
  const usedPctStr = totalSpace > 0 ? `${Math.round(usedPct)}%` : "0%"
  const snaps = parseInt(status.num_snapshots)

  const segments = breakdown
    ? [
        { label: "Dashcam", size: breakdown.cam_size, color: "#3b82f6" },
        ...(breakdown.car_downloads ?? []).map((d, i) => ({
          label: d.name,
          size: d.size,
          color: DOWNLOAD_COLORS[i % DOWNLOAD_COLORS.length],
        })),
        { label: "Music", size: breakdown.music_size, color: "#a855f7" },
        { label: "Lightshow", size: breakdown.lightshow_size, color: "#f59e0b" },
        { label: "Boombox", size: breakdown.boombox_size, color: "#ec4899" },
        { label: "Snapshots", size: breakdown.snapshots_size, color: "#6366f1" },
      ].filter((s) => s.size > 0)
    : []
  // Whatever the categories don't cover (system files, other data) so the
  // bar's length matches the used percentage in the header.
  if (breakdown) {
    const other =
      breakdown.total_space - breakdown.free_space - segments.reduce((sum, s) => sum + s.size, 0)
    if (segments.length > 0 && other > breakdown.total_space * 0.005)
      segments.push({ label: "Other", size: other, color: "#64748b" })
  }

  return (
    <StatusTile
      icon={<HardDriveIcon className="h-4 w-4" />}
      halo={getStorageHalo(status.storage_health)}
      title="Storage"
    >
      <div className="flex items-baseline gap-1.5">
        <span className="text-sm font-semibold text-slate-100">
          {formatBytes(usedSpace)}
        </span>
        <span className="text-[11px] text-slate-500">
          / {formatBytes(totalSpace)} · {usedPctStr} used
        </span>
      </div>
      <details className="group text-xs text-slate-400">
        <summary className="flex cursor-pointer list-none items-center gap-1.5 py-2 [&::-webkit-details-marker]:hidden">
          <ChevronRightIcon className="h-3.5 w-3.5 shrink-0 transition-transform group-open:rotate-90" />
          {status.storage_health?.message || "Storage managed automatically"}
        </summary>
        <p className="mt-1">Older snapshots are released when recording needs space. High usage is expected.</p>
        {snapshotSpaceLine(status.storage_health) && (
          <p className="mt-1">{snapshotSpaceLine(status.storage_health)}</p>
        )}
      </details>
      {drive && <DriveHealthLine drive={drive} tool={tool} compact />}
      {breakdown && segments.length > 0 ? (
        <>
          <div className="seg-bar">
            {segments.map((s) => (
              <div
                key={s.label}
                style={{
                  width: `${Math.max((s.size / breakdown.total_space) * 100, 0.5)}%`,
                  backgroundColor: s.color,
                }}
                title={`${s.label}: ${formatBytes(s.size)}`}
              />
            ))}
          </div>
          <div className="mt-1 flex flex-wrap gap-x-3 gap-y-1">
            {segments.map((s) => (
              <div key={s.label} className="flex items-center gap-1.5 text-[10px]">
                <span
                  className="inline-block h-1.5 w-1.5 rounded-full"
                  style={{ backgroundColor: s.color }}
                />
                <span className="text-slate-400">{s.label}</span>
                <span className="font-medium text-slate-300">
                  {formatBytes(s.size)}
                </span>
              </div>
            ))}
            <div className="flex items-center gap-1.5 text-[10px]">
              <span className="inline-block h-1.5 w-1.5 rounded-full bg-slate-700" />
              <span className="text-slate-400">Free</span>
              <span className="font-medium text-slate-300">
                {formatBytes(breakdown.free_space)}
              </span>
            </div>
          </div>
        </>
      ) : (
        <div className="bar">
          <div
            className="bg-gradient-to-r from-blue-500 to-blue-400"
            style={{ width: `${usedPct}%` }}
          />
        </div>
      )}
      {breakdown?.stores && <StoreBars stores={breakdown.stores} />}
      <TileDivider />
      <Row
        icon={<PhotoCameraIcon className="h-3.5 w-3.5" />}
        label={`${snaps.toLocaleString()} snapshots`}
        sub={
          snaps > 0 &&
          Number.isFinite(parseInt(status.snapshot_oldest)) &&
          Number.isFinite(parseInt(status.snapshot_newest))
            ? `${new Date(
                parseInt(status.snapshot_oldest) * 1000
              ).toLocaleDateString()} → ${new Date(
                parseInt(status.snapshot_newest) * 1000
              ).toLocaleDateString()}`
            : "—"
        }
      />
    </StatusTile>
  )
}

/** Short pill text for a long archive task. */
const WORK_PILL: Record<string, string> = {
  verifying: "Verifying",
  prehashing: "Pre-hashing",
  waiting_manager: "Waiting",
}

/** Progress for a long archive task (verifying, pre-hashing, waiting for
 *  Sentry Manager), shown when there's no upload or processing progress. */
function WorkBlock({ work }: { work: WorkProgress }) {
  // A clock for the wait's countdown, updated every 15 s.
  const [now, setNow] = useState(() => Date.now() / 1000)
  useEffect(() => {
    const timer = setInterval(() => setNow(Date.now() / 1000), 15_000)
    return () => clearInterval(timer)
  }, [])
  if (work.phase === "waiting_manager") {
    const next = work.next_check_unix ? Math.max(0, work.next_check_unix - now) : null
    return (
      <p className="text-sm text-slate-300">
        Waiting for Sentry Manager's checksums for {work.total.toLocaleString()} clip{work.total === 1 ? "" : "s"}
        {next !== null && ` · checking again in ${next < 60 ? "under a minute" : `${Math.round(next / 60)} min`}`}
      </p>
    )
  }
  const estimate = progressEstimate({
    current: work.done, total: work.total, etaSeconds: work.eta_seconds,
    etaState: work.eta_seconds == null ? "estimating" : undefined, sampledAt: work.updated_unix,
  })
  return (
    <>
      {work.total > 0
        ? <ProgressBlock current={work.done} total={work.total} eta={estimate} color="blue" />
        : <p className="text-sm text-slate-400">Starting…</p>}
      {work.detail && <p className="text-xs text-slate-400">{work.detail}</p>}
    </>
  )
}

const STATE_TONE: Record<ArchiveStateLine["tone"], string> = {
  ok: "text-slate-200", muted: "text-slate-400", warn: "text-amber-300", error: "text-red-300",
}

/** How the last archive went and what comes next, while nothing is running. */
function ArchiveStateBlock({ lines }: { lines: ArchiveStateLine[] }) {
  return (
    <div className="mt-4 flex flex-wrap items-start justify-between gap-3">
      <div role="status" className="min-w-0 flex-1 basis-52 space-y-1">
        {lines.map((line) => (
          <div key={line.text}>
            <p className={`text-sm ${STATE_TONE[line.tone]}`}>{line.text}</p>
            {line.links && (
              <p className="flex flex-wrap gap-x-4 text-sm">
                {line.links.map((link) => <Link key={link.to} to={link.to} className="py-1 text-blue-400 hover:text-blue-300">{link.label}</Link>)}
              </p>
            )}
          </div>
        ))}
      </div>
      <div className="flex max-w-full flex-col items-start gap-1.5"><ArchiveNowButton running={false} /></div>
    </div>
  )
}

function ActivityTile({ driveStats, archiveCycle, archiveProgress, processProgress, processing, work, archiveState, metric, status }: {
  driveStats: DriveStats | null
  archiveCycle: ArchiveCycle | null
  archiveProgress: ProcessProgress | null
  processProgress: ProcessProgress | null
  processing: boolean
  work: WorkProgress | null
  archiveState: ArchiveState | null
  metric: boolean
  status: PiStatus
}) {
  const keepAwake = useKeepAwake()
  const active = Boolean(archiveProgress || processing || archiveCycle || work)
  const progress = archiveProgress ?? processProgress
  // A long task (verifying, pre-hashing, waiting for Manager) shows when
  // there's no upload or processing progress to show.
  const showWork = !progress && work !== null
  const wifi = status.wifi_adapters ? status.wifi_adapters.find(adapter => adapter.connected)?.ssid : status.wifi_ssid
  const stateLines = active ? [] : archiveStateLines(archiveState, new Date(), wifi)
  const title = archiveProgress ? "Archiving footage" : processing ? "Processing clips" : showWork ? work!.label : archiveCycle ? "Archive in progress" : stateLines.length > 0 ? "Archive and library" : "Your library"
  const wifiRates = status.wifi_adapters
    ? status.wifi_adapters.filter(adapter => adapter.connected).map(adapter => ({ bps: adapter.tx_bps, state: adapter.rate_state }))
    : [{ bps: status.wifi_tx_bps ?? 0, state: status.wifi_rate_state }]
  const rates = [...wifiRates, { bps: status.ether_tx_bps ?? 0, state: status.ether_rate_state }]
  const rateState = ["live", "sampling", "stale", "unavailable", "disconnected"].find(state => rates.some(rate => rate.state === state))
  const upload = formatThroughput(rates.reduce((sum, rate) => sum + (rate.bps ?? 0), 0), rateState)
  return (
    <section aria-label="Archive and library" className="glass-card p-4 sm:p-5">
      <div className="tile-header">
        <span className="tile-icon halo-accent"><BoltIcon className="h-4 w-4" /></span>
        <h2 className="tile-title">{title}</h2>
        {active && <span className="tile-action"><Pill kind="accent"><LiveDot />{archiveProgress ? "Transfer" : processing ? "Processing" : showWork ? WORK_PILL[work!.phase] ?? "Working" : "Working"}</Pill></span>}
      </div>
      {active && (
        <div className="mt-4 space-y-3">
          {progress && progress.total > 0
            ? <ProgressBlock current={progress.current} total={progress.total} eta={archiveProgress ? archiveEstimate(archiveProgress) : progressEstimate(progress)} color={archiveProgress ? "emerald" : "blue"} />
            : showWork ? <WorkBlock work={work!} /> : <p className="text-sm text-slate-400">Preparing the next phase…</p>}
          <div className="flex flex-wrap items-center justify-between gap-3">
            <span className="text-xs text-slate-400">{archiveProgress ? `Upload ${upload} · estimate for transfer` : "Estimates apply to the current phase"}</span>
            <div className="min-w-40"><CancelArchiveButton key={archiveCycle?.id ?? "idle"} cycle={archiveCycle} unavailable={Boolean(archiveProgress)} /></div>
          </div>
        </div>
      )}
      {stateLines.length > 0 && <ArchiveStateBlock lines={stateLines} />}
      {driveStats ? (
        <dl className="mt-4 grid grid-cols-2 gap-4 border-t border-white/10 pt-4 sm:grid-cols-4">
          <div><dt className="text-xs text-slate-400">Clips</dt><dd className="mt-1 font-semibold text-slate-100">{driveStats.processed_count.toLocaleString()}</dd></div>
          <div><dt className="text-xs text-slate-400">Drives</dt><dd className="mt-1 font-semibold text-slate-100"><Link to="/drives" className="hover:text-emerald-300">{driveStats.drives_count.toLocaleString()}</Link></dd></div>
          <div><dt className="text-xs text-slate-400">Distance</dt><dd className="mt-1 font-semibold text-slate-100">{(metric ? driveStats.total_distance_km : driveStats.total_distance_mi).toFixed(0)} {metric ? "km" : "mi"}</dd></div>
          <div><dt className="text-xs text-slate-400">FSD</dt><dd className="mt-1 font-semibold"><Link to="/fsd" className="text-emerald-400">{driveStats.fsd_percent}%</Link></dd></div>
        </dl>
      ) : <p className="mt-4 text-sm text-slate-400">Loading library totals…</p>}
      {(keepAwake.mode === "manual" || keepAwake.mode === "auto") && <div className="mt-4 border-t border-white/10 pt-3"><KeepAwakeInline keepAwake={keepAwake} /></div>}
    </section>
  )
}

function ProgressBlock({
  current,
  total,
  eta,
  color,
}: {
  current: number
  total: number
  eta: string | null
  color: "emerald" | "blue"
}) {
  const pct = Math.max(0, Math.min(100, (current / total) * 100))
  const grad =
    color === "emerald"
      ? "bg-gradient-to-r from-emerald-500 to-emerald-400"
      : "bg-gradient-to-r from-blue-500 to-blue-400"
  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-2 text-sm text-slate-300 t-num">
        <span>
          {current.toLocaleString()} / {total.toLocaleString()}
          {eta && (
            <span
              className={`ml-1.5 ${
                color === "emerald" ? "text-emerald-400/70" : "text-blue-400/70"
              }`}
            >
              {eta}
            </span>
          )}
        </span>
        <span>{Math.round(pct)}%</span>
      </div>
      <div className="bar" role="progressbar" aria-label="Current phase progress" aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(pct)}>
        <div className={grad} style={{ width: `${pct}%` }} />
      </div>
    </>
  )
}

const KEEP_AWAKE_DURATIONS = [
  { label: "15m", value: 15 },
  { label: "30m", value: 30 },
  { label: "1h", value: 60 },
  { label: "2h", value: 120 },
]

function KeepAwakeInline({ keepAwake }: { keepAwake: ReturnType<typeof useKeepAwake> }) {
  const { status, mode, start, stop, pending, error } = keepAwake
  const [showDurations, setShowDurations] = useState(false)
  const durationId = useId()
  const durationRoot = useRef<HTMLDivElement>(null)
  const durationTrigger = useRef<HTMLButtonElement>(null)
  const durationMenu = useRef<HTMLDivElement>(null)
  const focusLast = useRef(false)
  const focusAfterStart = useRef(false)
  const actionRoot = useRef<HTMLSpanElement>(null)
  useEffect(() => {
    if (!showDurations) return
    const buttons = durationMenu.current?.querySelectorAll<HTMLButtonElement>('button')
    ;(focusLast.current ? buttons?.[buttons.length - 1] : buttons?.[0])?.focus()
    function outside(event: PointerEvent) {
      if (!durationRoot.current?.contains(event.target as Node)) setShowDurations(false)
    }
    document.addEventListener("pointerdown", outside)
    return () => document.removeEventListener("pointerdown", outside)
  }, [showDurations])
  useEffect(() => {
    if (focusAfterStart.current && !pending) {
      actionRoot.current?.querySelector<HTMLButtonElement>("button")?.focus()
      focusAfterStart.current = false
    }
  }, [pending, status.state])

  const isActive = status.state === "active"
  const isPending = status.state === "pending"
  const isIdle = status.state === "idle"
  const remainingMin = status.remaining_sec ? Math.ceil(status.remaining_sec / 60) : 0

  const value = isActive
    ? `${remainingMin}m`
    : isPending
    ? "Pending"
    : mode === "auto"
    ? "Auto"
    : "Idle"
  const sub = isActive
    ? status.problem ? "The car may fall asleep" : "Keeping car awake"
    : isPending
    ? "Waiting for archive..."
    : mode === "auto"
    ? status.stopped ? "Stopped for an hour, or until you reload" : "Activates on interaction"
    : "Tap to start"

  const iconColor = isActive
    ? "text-rose-400"
    : isPending
    ? "text-amber-400"
    : "text-blue-400"

  const actionBtn =
    mode === "manual" && isIdle ? (
      <div ref={durationRoot} className="relative" onBlur={event => {
        if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setShowDurations(false)
      }}>
        <button ref={durationTrigger} aria-label="Start web app keep-awake" aria-haspopup="menu" aria-expanded={showDurations}
          aria-controls={showDurations ? durationId : undefined}
          onKeyDown={event => {
            if (event.key === "ArrowDown" || event.key === "ArrowUp") { event.preventDefault(); focusLast.current = event.key === "ArrowUp"; setShowDurations(true) }
          }}
          onClick={() => { focusLast.current = false; setShowDurations(!showDurations) }}
          disabled={pending}
          className={DROPDOWN_TRIGGER}
        >
          Start
        </button>
        {showDurations && (
          <div ref={durationMenu} id={durationId} role="menu" aria-label="Keep-awake duration"
            className={`${DROPDOWN_SURFACE} absolute right-0 top-full z-50 mt-2 min-w-40 p-1.5`}
            onKeyDown={event => {
              const buttons = [...(durationMenu.current?.querySelectorAll<HTMLButtonElement>("button") ?? [])]
              const index = buttons.indexOf(document.activeElement as HTMLButtonElement)
              if (["ArrowDown", "ArrowUp", "Home", "End"].includes(event.key)) {
                event.preventDefault()
                const next = event.key === "Home" ? 0 : event.key === "End" ? buttons.length - 1 : (index + (event.key === "ArrowDown" ? 1 : -1) + buttons.length) % buttons.length
                buttons[next]?.focus()
              } else if (event.key === "Escape" || event.key === "Tab") {
                if (event.key === "Escape") { event.preventDefault(); event.stopPropagation() }
                setShowDurations(false); durationTrigger.current?.focus()
              }
            }}>
            {KEEP_AWAKE_DURATIONS.map((opt) => (
              <button
                key={opt.value}
                role="menuitem" tabIndex={-1}
                disabled={pending}
                onClick={() => {
                  focusAfterStart.current = true
                  void start(opt.value)
                  setShowDurations(false)
                }}
                className={`${DROPDOWN_OPTION} w-full`}
              >
                {opt.label}
              </button>
            ))}
          </div>
        )}
      </div>
    ) : isActive || isPending ? (
      <button
        onClick={stop}
        disabled={pending}
        className="rounded-lg bg-red-500/15 px-2.5 py-1 text-[11px] font-medium text-red-400 transition-colors hover:bg-red-500/25"
      >
        Stop
      </button>
    ) : null

  return (
    <div>
      <div className="flex items-center gap-2">
        <span className={`inline-flex ${iconColor}`}>
          {isActive ? (
            <CardiologyIcon className="h-3.5 w-3.5 animate-pulse" />
          ) : isPending ? (
            <TimerIcon className="h-3.5 w-3.5 animate-pulse" />
          ) : (
            <CardiologyIcon className="h-3.5 w-3.5" />
          )}
        </span>
        <span className="text-[10px] font-semibold uppercase tracking-wider text-slate-500">
          Web app keep-awake
        </span>
        {actionBtn && <span ref={actionRoot} className="ml-auto">{actionBtn}</span>}
      </div>
      <div className="mt-1 flex items-baseline gap-2">
        <span className="text-base font-semibold text-slate-100">{value}</span>
      </div>
      <p className="t-xs">{pending ? "Saving…" : sub}</p>
      {isActive && status.problem && <p role="alert" className="mt-1 text-xs text-amber-300">{status.problem}</p>}
      {error && <p role="alert" className="mt-1 text-xs text-red-300">{error}</p>}
    </div>
  )
}

function AwayModeTile() {
  const { status } = useAwayMode()
  const automatic = status.mode === "auto"
  const hasDeadline = !automatic && !!status.expires_at && status.remaining_sec !== undefined
  const remaining = Math.max(0, status.remaining_sec ?? 0)
  const h = Math.floor(remaining / 3600)
  const m = Math.floor((remaining % 3600) / 60)

  let totalSec = 0
  if (status.enabled_at && status.expires_at) {
    totalSec =
      (new Date(status.expires_at).getTime() -
        new Date(status.enabled_at).getTime()) /
      1000
  }
  const pct = totalSec > 0 ? ((totalSec - remaining) / totalSec) * 100 : 0

  return (
    <StatusTile
      icon={<WifiIcon className="h-4 w-4" />}
      halo="blue"
      title="Away Mode"
      badge={
        <Pill kind="sky">
          <LiveDot /> Active
        </Pill>
      }
    >
      <div className="flex items-baseline gap-1.5">
        <span className="text-lg font-semibold text-slate-100">
          {automatic ? "Automatic" : hasDeadline ? `${h}h ${m}m` : "Active"}
        </span>
        {hasDeadline && <span className="t-xs">remaining</span>}
      </div>
      {hasDeadline && <div className="bar" role="progressbar" aria-label="Away mode duration" aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(Math.max(0, Math.min(100, pct)))}>
        <div className="bg-sky-400" style={{ width: `${Math.max(0, Math.min(100, pct))}%` }} />
      </div>}
      {automatic && <p className="t-xs">Active while away</p>}
      {status.ap_ssid && (
        <p className="t-xs">
          AP <span className="t-mono text-slate-300">{status.ap_ssid}</span>
        </p>
      )}
    </StatusTile>
  )
}
