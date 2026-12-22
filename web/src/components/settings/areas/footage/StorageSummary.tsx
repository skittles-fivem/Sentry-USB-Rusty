import { useCallback, useEffect, useState, type ReactNode } from "react"
import { SettingRow } from "@/components/settings/rows/SettingsRows"
import { DriveHealthLine } from "@/components/storage/DriveHealth"
import { diskHealthOf, needsRecheck, toolInstalling, type DiskHealth } from "@/components/storage/diskHealth"
import type { PiStatus } from "@/lib/api"
import { cn, formatBytes } from "@/lib/utils"

interface StorageHealth {
  state: string
  device: string | null
  fstype: string | null
}

// The labels the Repair Storage card uses.
const HEALTH: Record<string, { label: string; tone: string }> = {
  healthy: { label: "Healthy", tone: "bg-accent/15 text-accent" },
  unmounted: { label: "Not mounted", tone: "bg-amber-400/15 text-amber-300" },
  corrupt: { label: "Corrupt", tone: "bg-red-400/15 text-red-300" },
  missing_images: { label: "Images missing", tone: "bg-amber-400/15 text-amber-300" },
  not_repairable: { label: "Not repairable", tone: "bg-white/[0.06] text-slate-400" },
  no_external: { label: "No external drive", tone: "bg-white/[0.06] text-slate-400" },
  unknown: { label: "Unknown", tone: "bg-white/[0.06] text-slate-400" },
}

function Value({ children, small }: { children: ReactNode; small?: string | null }) {
  return (
    <span className="text-right text-[13px] font-medium text-slate-100">
      {children}
      {small && <small className="block text-[11px] font-normal text-slate-500">{small}</small>}
    </span>
  )
}

const POLL_MS = 3000
/** About two minutes: enough for a slow drive check, then it stops asking. */
const MAX_POLLS = 40
/** While smartmontools installs (minutes): until it has finished. */
const INSTALL_POLL_MS = 10_000

/** Space, snapshots and the footage drive's health. */
export function StorageSummary({ status }: { status: PiStatus | null }) {
  const [health, setHealth] = useState<StorageHealth | null>(null)
  const [disk, setDisk] = useState<DiskHealth | null>(null)
  const [checking, setChecking] = useState(false)
  // Bumped by "Check again"; the effect below fetches (and polls) again.
  const [request, setRequest] = useState({ refresh: false, n: 0 })
  const apply = useCallback((data: StorageHealth | null) => {
    if (!data || typeof data.state !== "string") return
    setHealth(data)
    setDisk(diskHealthOf(data))
  }, [])
  useEffect(() => {
    let cancelled = false
    let timer: ReturnType<typeof setTimeout> | undefined
    let polls = 0
    // The first check after start, and "Check again", run in the background
    // on the server: ask again every few seconds until it has finished.
    const load = (url: string) => {
      fetch(url)
        .then((response) => (response.ok ? response.json() : null))
        .then((data: StorageHealth | null) => {
          if (cancelled) return
          apply(data)
          const next = diskHealthOf(data)
          // An install takes minutes: asked less often, for as long as it runs.
          if (toolInstalling(next)) {
            polls = 0
            timer = setTimeout(() => load("/api/storage/health"), INSTALL_POLL_MS)
          } else if (needsRecheck(next) && polls++ < MAX_POLLS) timer = setTimeout(() => load("/api/storage/health"), POLL_MS)
          else setChecking(false)
        })
        .catch(() => { if (!cancelled) setChecking(false) })
    }
    load(request.refresh ? "/api/storage/health?refresh_disk=1" : "/api/storage/health")
    return () => {
      cancelled = true
      clearTimeout(timer)
    }
  }, [apply, request])
  const checkAgain = () => {
    setChecking(true)
    setRequest((r) => ({ refresh: true, n: r.n + 1 }))
  }

  const total = parseInt(status?.total_space ?? "")
  const free = parseInt(status?.free_space ?? "")
  const known = total > 0 && free >= 0
  const usedPct = known ? Math.round(((total - free) / total) * 100) : 0
  const snapshots = parseInt(status?.num_snapshots ?? "")
  const state = health ? HEALTH[health.state] ?? HEALTH.unknown : null

  return (
    <>
      <SettingRow id="storage-space" label="Space">
        {known && (
          <>
            <span className="h-1.5 w-[150px] max-w-full overflow-hidden rounded-full bg-white/[0.08]">
              <i className={cn("block h-full rounded-full", usedPct >= 90 ? "bg-amber-400" : "bg-accent")} style={{ width: `${usedPct}%` }} />
            </span>
            <Value small={`${formatBytes(free)} free`}>{usedPct}% used</Value>
          </>
        )}
      </SettingRow>
      <SettingRow id="storage-snapshots" label="Snapshots">
        {Number.isFinite(snapshots) && <Value>{snapshots} kept</Value>}
      </SettingRow>
      <SettingRow id="storage-health" label="Health">
        {health && state && (
          <Value small={[health.device, health.fstype?.toUpperCase()].filter(Boolean).join(" · ") || null}>
            <span className={cn("inline-flex items-center gap-[5px] whitespace-nowrap rounded-full px-2 py-0.5 text-[10.5px] font-semibold", state.tone)}>
              <span className="h-1.5 w-1.5 rounded-full bg-current" />{state.label}
            </span>
          </Value>
        )}
      </SettingRow>
      {disk && (
        <SettingRow id="storage-drive-health" label="Drive health">
          <div className="flex min-w-0 flex-col items-end gap-2">
            {disk.drives.length === 0 && <span className="text-xs text-slate-400">Not checked yet</span>}
            {disk.drives.map((drive) => (
              <div key={drive.device} className="w-full text-right">
                {disk.drives.length > 1 && (
                  <div className="text-[10.5px] uppercase tracking-wide text-slate-500">
                    {drive.roles.includes("usb") ? "USB car drive" : drive.roles.includes("footage") ? (drive.roles.includes("system") ? "Footage & system drive" : "Footage drive") : "System drive"}
                  </div>
                )}
                <DriveHealthLine drive={drive} tool={disk.tool} alignEnd />
              </div>
            ))}
            <button type="button" className="action-chip" disabled={checking || disk.refreshing === true} onClick={checkAgain}>
              {checking || disk.refreshing ? "Checking…" : "Check again"}
            </button>
          </div>
        </SettingRow>
      )}
    </>
  )
}
