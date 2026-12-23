import { useEffect, useRef, useState } from "react"
import { ProgressActivityIcon } from "@/components/icons"
import { RowButton, RowError, RowSwitch, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { PrefSwitch } from "@/components/settings/areas/updates/PrefSwitch"
import { useSystemPackages, type PackagesStatus, type PendingPackage } from "@/components/settings/areas/updates/useSystemPackages"
import { api } from "@/lib/api"
import { archiveRunning, restartNote } from "@/lib/restartNote"
import { agoText } from "@/lib/schedules"
import { cn } from "@/lib/utils"

function count(n: number, word: string) {
  return `${n} ${word}${n === 1 ? "" : "s"}`
}

/** Each pending package with the version it has and the one it would get. */
function PendingList({ pending, includeBoot }: { pending: PendingPackage[]; includeBoot: boolean }) {
  // The packages an install would touch come first.
  const ordered = [...pending].sort((a, b) => Number(a.boot) - Number(b.boot) || a.name.localeCompare(b.name))
  return (
    <details className="text-xs text-slate-500">
      <summary className="cursor-pointer select-none hover:text-slate-300">Versions</summary>
      <ul className="mt-2 max-h-64 overflow-y-auto rounded-lg border border-white/[0.06] bg-white/[0.02] px-3 py-2">
        {ordered.map((p) => (
          <li key={p.name} className={cn("flex flex-wrap items-baseline gap-x-2 py-0.5", p.boot && !includeBoot && "opacity-45")}>
            <span className="t-mono text-slate-300">{p.name}</span>
            <span className="t-mono min-w-0 break-all">{p.from} → {p.to}</span>
            {p.boot && <span className="text-[10px] uppercase tracking-[0.06em] text-amber-300/80">kernel & firmware</span>}
          </li>
        ))}
      </ul>
    </details>
  )
}

/** What installing after an archive last did, or what it waits for. */
function automaticText(automatic: PackagesStatus["automatic"]): string | null {
  if (automatic?.waits) return `${automatic.waits.restart ? "The restart" : "The install"} waits for a later archive: ${automatic.waits.reason}`
  if (!automatic?.installed_at) return null
  return `${automatic.installed ? `${automatic.installed} installed` : "Installed"} ${agoText(automatic.installed_at * 1000, Date.now())}`
}

interface PackagesLog {
  lines: string[]
  truncated: boolean
}

/**
 * apt's output as it is written. Polls while the check or install runs, open
 * or closed, since the closed summary shows the newest line (a service restart
 * mid-install would drop a live socket); reads once when opened afterwards.
 * Keeps the newest line in view unless the reader scrolled up.
 */
function LiveOutput({ running, defaultOpen }: { running: boolean; defaultOpen: boolean }) {
  const [open, setOpen] = useState(defaultOpen)
  const [log, setLog] = useState<PackagesLog | null>(null)
  const box = useRef<HTMLPreElement>(null)
  const pinned = useRef(true)

  useEffect(() => {
    if (!open && !running) return
    let stopped = false
    const load = () => {
      fetch("/api/system/packages/log")
        .then((response) => response.ok ? response.json() : null)
        .then((data: PackagesLog | null) => { if (data && !stopped) setLog(data) })
        .catch(() => { /* the next poll tries again */ })
    }
    load()
    if (!running) return () => { stopped = true }
    const timer = window.setInterval(load, 1500)
    return () => { stopped = true; window.clearInterval(timer) }
  }, [open, running])

  useEffect(() => {
    const el = box.current
    if (el && pinned.current) el.scrollTop = el.scrollHeight
  }, [log])

  const last = log?.lines.length ? log.lines[log.lines.length - 1] : null
  return (
    <details className="text-xs text-slate-500" open={open} onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary className="cursor-pointer select-none hover:text-slate-300">
        Live output{!open && running && last ? <span className="t-mono ml-2 text-slate-400">{last}</span> : null}
      </summary>
      <pre ref={box} data-testid="packages-live-output"
        onScroll={(e) => { const el = e.currentTarget; pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24 }}
        className="t-mono mt-2 max-h-72 overflow-auto whitespace-pre-wrap break-all rounded-lg border border-white/[0.06] bg-black/30 px-3 py-2 text-[11px] leading-relaxed text-slate-300">
        {log == null ? "Loading…"
          : log.lines.length === 0 ? (running ? "Waiting for output…" : "No output yet.")
            : (log.truncated ? "… earlier lines left out\n" : "") + log.lines.join("\n")}
      </pre>
    </details>
  )
}

/** Operating-system package updates. Renders nothing on a system without apt. */
export function SystemPackages() {
  const packages = useSystemPackages()
  const [includeBoot, setIncludeBoot] = useState(false)
  const [confirming, setConfirming] = useState(false)
  const [interrupts, setInterrupts] = useState<{ archiving: boolean; cameraWroteSecs?: number }>({ archiving: false })
  const { status, busy } = packages
  if (!status?.supported) return null

  const boot = status.pending.filter((p) => p.boot)
  const regular = status.pending.length - boot.length
  const chosen = includeBoot ? status.pending.length : regular
  const checked = status.checked_at > 0
  const installing = status.state === "installing"
  const restartNeeded = status.state === "restart_needed"

  const summary = restartNeeded || installing ? status.message
    : status.state === "checking" ? "Checking"
      : !checked ? undefined
        : status.pending.length === 0 ? "Up to date"
          : boot.length ? `${count(regular, "update")} · ${boot.length} kernel & firmware` : count(regular, "update")
  const automatic = automaticText(status.automatic)
  const failure = packages.error ?? (status.state === "failed" ? status.message : null)

  return (
    <SettingsGroup title="Operating system">
      <SettingRow id="system_packages" label="Raspberry Pi OS packages" hint={summary}
        below={<>
          {installing && (
            <div className="h-1 overflow-hidden rounded-full bg-white/10" role="progressbar" aria-valuenow={status.progress} aria-valuemin={0} aria-valuemax={100}>
              <div className="h-full rounded-full bg-blue-500 transition-[width]" style={{ width: `${status.progress}%` }} />
            </div>
          )}
          {confirming && chosen > 0 && <p role="status" className="text-[11.5px] text-amber-300">The Pi restarts afterwards. {restartNote(interrupts)}</p>}
          {failure && <RowError>{failure}</RowError>}
          {(busy || status.state === "failed" || restartNeeded) && (
            <LiveOutput running={busy} defaultOpen={busy || status.state === "failed"} />
          )}
          {checked && !installing && !restartNeeded && status.pending.length > 0 && (
            <PendingList pending={status.pending} includeBoot={includeBoot} />
          )}
        </>}>
        {restartNeeded ? (
          <RowButton kind="solid" disabled={packages.restarting} onClick={() => { void packages.restart() }}>
            {packages.restarting ? "Restarting" : "Restart Pi"}
          </RowButton>
        ) : (
          <>
            <RowButton disabled={busy} onClick={() => { setConfirming(false); void packages.check() }}>
              {status.state === "checking" ? <><ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Checking</> : "Check"}
            </RowButton>
            {checked && chosen > 0 && (
              <RowButton kind={confirming ? "destructive" : "solid"} disabled={busy}
                onClick={() => {
                  if (!confirming) {
                    setConfirming(true)
                    setInterrupts({ archiving: false })
                    void Promise.all([archiveRunning(), api.getStatus().catch(() => null)])
                      .then(([archiving, pi]) => setInterrupts({ archiving, cameraWroteSecs: pi?.cam_last_write_secs }))
                    return
                  }
                  setConfirming(false)
                  void packages.install(includeBoot)
                }}>
                {installing ? <><ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Installing</>
                  : confirming ? `Install ${chosen}? Restart afterwards` : `Install ${chosen}`}
              </RowButton>
            )}
          </>
        )}
      </SettingRow>
      {!restartNeeded && checked && boot.length > 0 && (
        <SettingRow id="system_packages" label="Include kernel & firmware"
          hint="A bad one can stop the Pi from starting. Sentry USB's Wi-Fi firmware is kept.">
          <RowSwitch label="Include kernel & firmware" checked={includeBoot} disabled={busy}
            onChange={(next) => { setIncludeBoot(next); setConfirming(false) }} />
        </SettingRow>
      )}
      <PrefSwitch settingKey="auto_install_os_packages" label="Install after archiving" hint="Restarts the Pi. Kernel & firmware wait for the Install button."
        on="enabled" off="disabled" isOn={(value) => value === "enabled"}
        below={automatic && <p className="text-xs text-slate-500">{automatic}</p>}
        info={{
          title: "Automatic package updates",
          body: <>
            <p>Checks at most once a day, after archiving new footage, and installs what is waiting. Then the Pi restarts.</p>
            <p>The car must be ready, as for automatic Sentry USB updates, and those go first. Until it is, the install or the restart waits for a later archive.</p>
            <p>Kernel and firmware updates are never installed automatically. Use the Install button for those.</p>
            <p>After a failure it waits a day before it tries again.</p>
          </>,
        }} />
    </SettingsGroup>
  )
}
