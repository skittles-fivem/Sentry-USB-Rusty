import { SelectMenu } from "@/components/ui/SelectMenu"
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react"
import { CheckCircleIcon, ChevronRightIcon, DeleteIcon, ErrorIcon, HardDriveIcon, ProgressActivityIcon, ScheduleIcon } from "@/components/icons"
import { Modal } from "@/components/ui/Modal"
import type { ManagedStorageHealth } from "@/lib/api"
import { responseError } from "@/lib/file-upload"
import { Link } from "react-router-dom"
import { formatAgo, useClipsRefresh } from "@/hooks/useClipsRefresh"
import { archiveDetails, archiveReason, READY_TO_DELETE, type ArchiveCoverage } from "@/lib/snapshotArchive"
import { settingsHref } from "@/lib/settings/areas"

interface SnapshotEntry {
  id: string
  /** Removable USB drive mode: the drive this snapshot is on. */
  store?: "sd" | "usb"
  // Reclaim is cumulative: this snapshot and every older holder of shared blocks.
  cumulative_reclaim_bytes: number | null
  older_count: number
  created_unix: number
  archive?: ArchiveCoverage | null
}
interface FreeSpace {
  total_bytes: number
  used_bytes: number
  available_bytes: number
  mounted: boolean
  storage_health?: ManagedStorageHealth
}
interface Deletion {
  entries: SnapshotEntry[]
  estimate: number | null
  through: boolean
  /** Opened from a phone's one Delete button: the dialog asks which of the two. */
  chooseFor?: SnapshotEntry
}
/** Rows shown before Show more. One an hour is under a day's worth. */
const PAGE_ROWS = 20
const SORT_KEY = "snapshots-sort"
function rememberedSort(): string {
  try { if (localStorage.getItem(SORT_KEY) === "newest") return "newest" } catch { /* not remembered */ }
  return "oldest"
}
const buttonClass =
  "inline-flex min-h-9 items-center justify-center gap-2 rounded-xl border border-white/10 px-3 py-2 text-sm text-slate-300 hover:bg-white/5 disabled:opacity-50"
function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return "0 B"
  const unit = Math.min(Math.floor(Math.log(bytes) / Math.log(1024)), 3)
  return `${(bytes / 1024 ** unit).toFixed(unit ? 1 : 0)} ${["B", "KB", "MB", "GB"][unit]}`
}
function formatDate(unix: number) {
  return unix
    ? new Date(unix * 1000).toLocaleString(undefined, { month: "short", day: "numeric", year: "numeric", hour: "numeric", minute: "2-digit" })
    : "Unknown date"
}

const tagClass = "inline-flex items-center gap-1 rounded-full border px-2 py-0.5 text-[11px] font-medium"

/** GET /api/snapshots/live */
interface LiveStatus {
  car_last_write_ts: number | null
  next_scheduled_ts: number | null
  server_ts: number
}
/** The car counts as recording if it wrote to its drive this recently. */
const RECORDING_WITHIN_SECS = 120

/** The top row: footage the car has recorded that isn't in a snapshot yet.
 *  The car's drive is never read directly while the car writes to it (that
 *  could see half-updated folders); "Snapshot now" takes a real snapshot the
 *  same safe way the scheduled ones are taken, and the new clips then show
 *  up as a new snapshot row. */
export function LiveRow({ onSnapshotTaken, reloadKey = 0 }: { onSnapshotTaken: () => void; reloadKey?: number }) {
  const [live, setLive] = useState<LiveStatus | null>(null)
  const { fresh, note, load: loadFresh, request: snapshotNow } = useClipsRefresh(onSnapshotTaken)
  // Ages tick every second: the Pi's clock = this browser's clock + offset,
  // measured at each fetch, so "Car last wrote 12 s ago" counts up live
  // between polls without trusting the browser's clock to be set right.
  const [clockOffset, setClockOffset] = useState(0)
  const [localNow, setLocalNow] = useState(() => Date.now() / 1000)
  useEffect(() => {
    const ticker = setInterval(() => setLocalNow(Date.now() / 1000), 1000)
    return () => clearInterval(ticker)
  }, [])
  const load = useCallback(async () => {
    try {
      const [l] = await Promise.all([fetch("/api/snapshots/live"), loadFresh()])
      if (l.ok) {
        const next: LiveStatus = await l.json()
        setLive(next)
        const at = Date.now() / 1000
        setClockOffset(next.server_ts - at)
        setLocalNow(at)
      }
    } catch {
      // Offline for a moment: keep the last values.
    }
  }, [loadFresh])
  // The page's Refresh button bumps reloadKey: reload now, not at the next poll.
  useEffect(() => {
    if (!reloadKey) return
    const now = setTimeout(() => void load(), 0)
    return () => clearTimeout(now)
  }, [reloadKey, load])
  // Poll every 10 s, every 5 s while a snapshot is being taken; the first
  // load is scheduled like the others rather than run inside the effect.
  useEffect(() => {
    const refreshing = fresh?.refreshing === true
    const first = setTimeout(() => void load(), 0)
    const timer = setInterval(() => {
      if (!document.hidden) void load()
    }, refreshing ? 5000 : 10000)
    return () => {
      clearTimeout(first)
      clearInterval(timer)
    }
  }, [load, fresh?.refreshing])
  const now = live ? localNow + clockOffset : fresh?.server_ts ?? 0
  const carAge = live?.car_last_write_ts != null ? now - live.car_last_write_ts : null
  const recording = carAge !== null && carAge <= RECORDING_WITHIN_SECS
  const snapAge = fresh?.snapshot_ts != null ? now - fresh.snapshot_ts : null
  const nextIn = live?.next_scheduled_ts != null ? live.next_scheduled_ts - now : null
  const waitFor = fresh?.next_refresh_ts != null && fresh.next_refresh_ts > now ? fresh.next_refresh_ts - now : null
  return (
    <section aria-label="Live" className="glass-card flex flex-wrap items-center justify-between gap-3 border-l-2 border-l-red-400 px-4 py-3">
      <div className="min-w-48 flex-1">
        <p className="flex flex-wrap items-center gap-2 text-sm font-medium text-slate-200">
          <span className={`${tagClass} ${recording ? "border-red-400/40 bg-red-500/15 text-red-300" : "border-white/10 bg-white/5 text-slate-400"}`}>
            <span className={`h-1.5 w-1.5 rounded-full ${recording ? "animate-pulse bg-red-400" : "bg-slate-500"}`} />
            {recording ? "Live · recording" : "Live · not recording"}
          </span>
          Footage not in a snapshot yet
        </p>
        <p className="mt-1 text-xs text-slate-400">
          {carAge === null ? "Car's last write unknown" : `Car last wrote ${formatAgo(carAge)} ago`}
          {snapAge !== null && ` · newest snapshot ${formatAgo(snapAge)} ago`}
          {nextIn !== null && (nextIn > 0 ? ` · next scheduled in ${formatAgo(nextIn)}` : " · scheduled snapshot due now")}
        </p>
        {fresh?.refreshing && <p className="mt-1 text-xs text-slate-400">This can take a minute or two: it waits for the car to pause writing.</p>}
        {note && <p role="status" className="mt-1 text-xs text-amber-300">{note}</p>}
      </div>
      <button
        className={buttonClass}
        disabled={!fresh || fresh.refreshing || waitFor !== null}
        onClick={() => void snapshotNow()}
        title="Takes a snapshot now, the same way the scheduled ones are taken, so the clips recorded since the last one show up."
      >
        {fresh?.refreshing ? (
          <><ProgressActivityIcon className="h-4 w-4 animate-spin" /> Taking snapshot…</>
        ) : waitFor !== null ? (
          `Snapshot now (in ${formatAgo(waitFor)})`
        ) : (
          "Snapshot now"
        )}
      </button>
    </section>
  )
}

/** The archive check's progress (GET /api/snapshots → verification). */
export interface VerifyProgress {
  running: boolean
  checked: number
  total: number
  stopped: string | null
  queued: number
}

/** Verify now, where the clips are waiting. The Pi's own answer is shown: it
 *  may start at once, after the current archive, or only once it is home. */
function VerifyNow({ onAsked }: { onAsked: () => void }) {
  const [settings, setSettings] = useState<{ verify?: boolean; auto_delete?: boolean } | null>(null)
  const [confirming, setConfirming] = useState(false)
  const [busy, setBusy] = useState(false)
  const [reply, setReply] = useState<{ text: string; failed: boolean } | null>(null)
  useEffect(() => {
    let active = true
    fetch("/api/archive-verify/settings")
      .then((response) => (response.ok ? response.json() : null))
      .then((data) => { if (active && typeof data?.auto_delete === "boolean") setSettings(data) })
      .catch(() => { /* Without the settings there is no button; the line above still says what waits. */ })
    return () => { active = false }
  }, [])
  async function verify() {
    setConfirming(false)
    setBusy(true)
    setReply(null)
    try {
      const response = await fetch("/api/archive-verify/now", { method: "POST" })
      const data = await response.json().catch(() => null)
      if (!response.ok) throw new Error(data?.error ?? "Could not start verification. Try again.")
      setReply({ text: data?.message ?? "Verifying now.", failed: false })
      onAsked()
    } catch (e) {
      setReply({ text: e instanceof Error ? e.message : "Could not start verification. Try again.", failed: true })
    }
    setBusy(false)
  }
  if (!settings || settings.verify === false) return null
  if (!settings.auto_delete)
    return (
      <p className="text-slate-400">
        Verify now needs “Delete snapshots once verified twice”.{" "}
        <Link to={settingsHref({ area: "footage", row: "archive-verify-delete" })} className="text-blue-400 hover:text-blue-300">Open that setting</Link>
      </p>
    )
  return (
    <>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <button type="button" className={buttonClass} disabled={busy} onClick={() => setConfirming(true)}>
          {busy ? <><ProgressActivityIcon className="h-4 w-4 animate-spin" /> Starting…</> : "Verify now"}
        </button>
        <span className="min-w-0 flex-1 basis-48 text-slate-400">Snapshots verified twice are then removed from the Pi.</span>
      </div>
      {reply && <p role={reply.failed ? "alert" : "status"} className={reply.failed ? "text-red-300" : "text-emerald-300"}>{reply.text}</p>}
      {confirming && (
        <Modal
          title="Verify now?"
          onClose={() => setConfirming(false)}
          footer={
            <div className="flex justify-end gap-2">
              <button type="button" className={buttonClass} onClick={() => setConfirming(false)}>Cancel</button>
              <button type="button" className={`${buttonClass} border-blue-400/40 text-blue-300`} onClick={() => void verify()}>Verify now</button>
            </div>
          }
        >
          <p className="text-sm text-slate-300">
            The Pi checks the waiting clips against the archive server twice. Snapshots that pass both checks are then
            deleted from the Pi, and the archive server holds the only copy. The newest snapshot is always kept.
          </p>
        </Modal>
      )}
    </>
  )
}

/** One line under the Live row: is the archive check running now, and if
 *  not, what's waiting and when it happens. */
export function VerifyBanner({ progress, onAsked }: { progress: VerifyProgress | null; onAsked?: () => void }) {
  if (!progress || (!progress.running && progress.queued === 0)) return null
  const pct = progress.total ? Math.round((progress.checked / progress.total) * 100) : 0
  return (
    <div aria-label="Archive check" className="glass-card space-y-2 px-4 py-3 text-xs text-slate-300">
      {progress.running ? (
        <>
          <p className="flex items-center gap-2">
            <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin text-sky-300" />
            Checking the archive now: {progress.checked.toLocaleString()} of {progress.total.toLocaleString()} clips in
            this pass
          </p>
          <div className="h-1.5 overflow-hidden rounded-full bg-white/10" role="progressbar" aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct}>
            <div className="h-full bg-sky-400" style={{ width: `${pct}%` }} />
          </div>
        </>
      ) : (
        <p>
          {progress.queued.toLocaleString()} clip{progress.queued === 1 ? "" : "s"} waiting to be checked. Checking runs at
          home, after each archive and while the car stays parked.
          {progress.stopped ? ` The last pass stopped early: ${progress.stopped}.` : ""}
        </p>
      )}
      {!progress.running && onAsked && <VerifyNow onAsked={onAsked} />}
      <p className="text-slate-500">
        Snapshots share most of their clips, so several snapshots move forward together as clips are checked.
      </p>
    </div>
  )
}

/** How often the Snapshots page reloads itself while visible. */
export const AUTO_REFRESH_MS = 60_000

/** Word typed to confirm deleting snapshots that aren't fully verified. */
export const UNVERIFIED_DELETE_WORD = "DELETE"

/** Selected snapshots whose footage isn't fully verified on the archive
 *  server. Without verification data (verification off, no archive) there's
 *  nothing to warn about, so they don't count. */
function unverifiedCount(entries: SnapshotEntry[]): number {
  return entries.filter((e) => e.archive && e.archive.state !== "verified" && e.archive.state !== "nothing").length
}

/** One tag in a snapshot row. With `onToggle` a button that opens what it means. */
function RowTag({ tone, title, open, onToggle, children }: {
  tone: string
  title: string
  open?: boolean
  onToggle?: () => void
  children: ReactNode
}) {
  if (!onToggle) return <span className={`${tagClass} ${tone}`} title={title}>{children}</span>
  return (
    <button type="button" className={`${tagClass} ${tone} relative before:absolute before:-inset-x-1 before:-inset-y-2.5`} title={title} aria-expanded={open} onClick={onToggle}>
      {children}
      <ChevronRightIcon className={`h-3 w-3 opacity-70 transition-transform ${open ? "rotate-90" : ""}`} />
    </button>
  )
}

/** "Verified on archive" and related tags for one snapshot row. */
export function ArchiveTag({ archive, open, onToggle }: { archive?: ArchiveCoverage | null; open?: boolean; onToggle?: () => void }) {
  if (!archive || archive.state === "nothing") return null
  const tag = { title: archiveDetails(archive, formatDate).join(" "), open, onToggle }
  switch (archive.state) {
    case "verified":
      return (
        <RowTag {...tag} tone="border-emerald-400/30 bg-emerald-400/10 text-emerald-300">
          <CheckCircleIcon className="h-3 w-3" />
          Verified on archive{archive.verified_twice === archive.clips ? " ×2" : ""}
        </RowTag>
      )
    case "pending":
      return (
        <RowTag {...tag} tone="border-sky-400/30 bg-sky-400/10 text-sky-300">
          <ScheduleIcon className="h-3 w-3" />
          Verifying {archive.verified} / {archive.clips}
          <span className="ml-1 inline-block h-1 w-10 overflow-hidden rounded-full bg-sky-400/20" aria-hidden="true">
            <span className="block h-full bg-sky-300" style={{ width: `${archive.clips ? Math.round((archive.verified / archive.clips) * 100) : 0}%` }} />
          </span>
        </RowTag>
      )
    case "failed":
      return (
        <RowTag {...tag} tone="border-red-400/30 bg-red-400/10 text-red-300">
          <ErrorIcon className="h-3 w-3" />
          Checksum mismatch · re-sending
        </RowTag>
      )
    case "partial":
      return (
        <RowTag {...tag} tone="border-amber-400/30 bg-amber-400/10 text-amber-300">
          {archive.verified} / {archive.clips} verified
          {archive.pending > 0 && ` · ${archive.pending} queued`}
          {(archive.unconfirmed ?? 0) > 0 && ` · ${archive.unconfirmed} unconfirmed`}
        </RowTag>
      )
    default:
      return (
        <RowTag {...tag} tone="border-white/10 bg-white/5 text-slate-400">
          {archive.pending > 0 ? `0 / ${archive.clips} verified · ${archive.pending} queued` : "Not archived yet"}
        </RowTag>
      )
  }
}

export default function Snapshots() {
  const [snapshots, setSnapshots] = useState<SnapshotEntry[]>([])
  const [allocated, setAllocated] = useState(0)
  const [free, setFree] = useState<FreeSpace | null>(null)
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const [pending, setPending] = useState(false)
  const [sort, setSort] = useState(rememberedSort)
  const [hoverPreview, setHoverPreview] = useState<{ id: string; through: boolean } | null>(null)
  const [focusPreview, setFocusPreview] = useState<{ id: string; through: boolean } | null>(null)
  const [deletion, setDeletion] = useState<Deletion | null>(null)
  const [deleting, setDeleting] = useState(false)
  const [confirmWord, setConfirmWord] = useState("")
  // Bumped by the Refresh button so the Live row reloads too.
  const [liveReload, setLiveReload] = useState(0)
  const [verification, setVerification] = useState<VerifyProgress | null>(null)
  const [completed, setCompleted] = useState(0)
  // The one row whose tag is explained.
  const [openTag, setOpenTag] = useState<string | null>(null)
  // Until when to look often for a check that was just asked for.
  const [verifyAsked, setVerifyAsked] = useState(false)
  const [rows, setRows] = useState(PAGE_ROWS)
  const inFlight = useRef(false)
  const requestId = useRef(0)
  const abort = useRef<AbortController | null>(null)
  const refresh = useCallback(async (force = false) => {
    if (inFlight.current && !force) return
    abort.current?.abort()
    const id = ++requestId.current
    inFlight.current = true
    const controller = new AbortController()
    abort.current = controller
    let timedOut = false
    const timeout = setTimeout(() => { timedOut = true; controller.abort() }, 20000)
    return Promise.all([
      fetch("/api/snapshots", { signal: controller.signal }),
      fetch("/api/backingfiles/free-space", { signal: controller.signal }),
    ]).then(async ([listResponse, spaceResponse]) => {
      if (!listResponse.ok) throw new Error(await responseError(listResponse, "Could not load snapshots"))
      const data = await listResponse.json()
      if (controller.signal.aborted || id !== requestId.current) return
      setSnapshots(data.snapshots ?? [])
      setAllocated(data.total_allocated_bytes ?? 0)
      setPending(data.sizes_pending === true)
      setVerification(data.verification ?? null)
      if (spaceResponse.ok) {
        const space = await spaceResponse.json()
        if (!controller.signal.aborted && id === requestId.current) setFree(space)
      }
    }).catch(e => {
      if (id === requestId.current && (!controller.signal.aborted || timedOut))
        setError(timedOut ? "Loading snapshots timed out. Please retry." : e instanceof Error ? e.message : "Could not load snapshots")
    }).finally(() => {
      clearTimeout(timeout)
      if (id === requestId.current) {
        inFlight.current = false
        if (!controller.signal.aborted || timedOut) setLoading(false)
      }
    })
  }, [])
  useEffect(() => {
    void refresh(true)
    return () => abort.current?.abort()
  }, [refresh])
  useEffect(() => {
    if (!pending || deleting) return
    const timer = setInterval(() => {
      if (!document.hidden) void refresh()
    }, 4000)
    return () => clearInterval(timer)
  }, [pending, deleting, refresh])
  // Keep the list current: new snapshots (every 58 minutes, at boot, before
  // each archive) and verification progress appear without a manual Refresh.
  // Every minute while the page is visible, and at once when it becomes
  // visible again. Never during a deletion or while its dialog is open; a
  // request already in flight is left alone (refresh() skips while one runs).
  const deletionOpen = deletion !== null
  // While an archive check runs, refresh every 10 s so the tags move with it.
  const checking = verification?.running === true
  const onSnapshotTaken = useCallback(() => { void refresh(true) }, [refresh])
  useEffect(() => {
    if (deleting || deletionOpen) return
    const timer = setInterval(() => {
      if (!document.hidden) void refresh()
    }, checking ? 10_000 : verifyAsked ? 5_000 : AUTO_REFRESH_MS)
    const onVisible = () => {
      if (!document.hidden) void refresh()
    }
    document.addEventListener("visibilitychange", onVisible)
    return () => {
      clearInterval(timer)
      document.removeEventListener("visibilitychange", onVisible)
    }
  }, [deleting, deletionOpen, refresh, checking, verifyAsked])
  // Two minutes is enough for a check to start; after that the usual pace.
  useEffect(() => {
    if (!verifyAsked) return
    const timer = setTimeout(() => setVerifyAsked(false), 120_000)
    return () => clearTimeout(timer)
  }, [verifyAsked])
  const oldest = useMemo(
    () =>
      // Equal timestamps retain API order: its cumulative estimates use that prefix.
      [...snapshots].sort((a, b) => a.created_unix - b.created_unix),
    [snapshots],
  )
  const bothDrives = snapshots.some((s) => s.store === "usb")
  const visible = sort === "oldest" ? oldest : [...oldest].reverse()

  function selectionFor(snapshot: SnapshotEntry, through: boolean): Deletion {
    // Only this drive's snapshots: they share blocks with each other, and
    // "older" on the other drive frees nothing here.
    const onDrive = oldest.filter((s) => s.store === snapshot.store)
    const index = onDrive.findIndex((s) => s.id === snapshot.id)
    const entries = through ? onDrive.slice(0, index + 1) : [snapshot]
    return {
      entries,
      estimate: through || index === 0 ? snapshot.cumulative_reclaim_bytes : null,
      through,
    }
  }
  const previewTarget = hoverPreview ?? focusPreview
  const previewSnapshot = previewTarget && snapshots.find(s => s.id === previewTarget.id)
  const preview = deletion ?? (previewSnapshot && previewTarget ? selectionFor(previewSnapshot, previewTarget.through) : null)
  const previewIds = new Set(preview?.entries.map(s => s.id))
  function askDelete(snapshot: SnapshotEntry, through: boolean, choose = false) {
    setError(null)
    setCompleted(0)
    setHoverPreview(null)
    setFocusPreview(null)
    setConfirmWord("")
    setDeletion({ ...selectionFor(snapshot, through), chooseFor: choose && snapshot.older_count > 0 ? snapshot : undefined })
  }
  // Deleting footage that may exist nowhere else needs the word typed.
  const unverifiedSelected = deletion ? unverifiedCount(deletion.entries) : 0
  const confirmBlocked = unverifiedSelected > 0 && confirmWord.trim().toUpperCase() !== UNVERIFIED_DELETE_WORD
  async function confirmDelete() {
    if (!deletion || deleting || confirmBlocked) return
    abort.current?.abort()
    requestId.current++
    inFlight.current = false
    setDeleting(true)
    setError(null)
    let removed = 0
    try {
      // Use exactly the reviewed IDs; new snapshots cannot enter this selection.
      for (const entry of deletion.entries) {
        const controller = new AbortController()
        let timeout: ReturnType<typeof setTimeout> | undefined
        const deadline = new Promise<never>((_, reject) => {
          timeout = setTimeout(() => {
            reject(new Error(`Deletion of ${entry.id} timed out and may still complete. Check the refreshed list before selecting again.`))
            controller.abort()
          }, 30000)
        })
        try {
          await Promise.race([deadline, (async () => {
            const response = await fetch(`/api/snapshots/${encodeURIComponent(entry.id)}`, {
              method: "DELETE", signal: controller.signal,
            })
            if (!response.ok && response.status !== 404)
              throw new Error(await responseError(response, `Could not delete ${entry.id}`))
          })()])
        } finally {
          clearTimeout(timeout)
        }
        removed++
        setCompleted(removed)
        setSnapshots((old) => old.filter((s) => s.id !== entry.id))
      }
      setDeletion(null)
    } catch (e) {
      setError(
        `${removed} of ${deletion.entries.length} snapshots confirmed removed. ${e instanceof Error ? e.message : "Deletion failed"}`,
      )
      setDeletion(null)
    } finally {
      setDeleting(false)
      await refresh(true)
    }
  }
  const health = free?.storage_health
  const usage = free?.total_bytes ? Math.min(100, (free.used_bytes / free.total_bytes) * 100) : 0
  const color =
    health?.state === "fail"
      ? "bg-red-400"
      : health?.state === "warn"
        ? "bg-amber-400"
        : "bg-emerald-400"
  return (
    <div className="space-y-5">
      <header className="flex flex-wrap items-center justify-between gap-3">
        <h1 className="text-2xl font-bold text-slate-100">Snapshots</h1>
        <button
          className={buttonClass}
          disabled={loading || deleting}
          onClick={() => {
            setError(null)
            setLiveReload((n) => n + 1)
            void refresh()
          }}
        >
          Refresh
        </button>
      </header>
      <section className="glass-card space-y-3 p-5">
        <div className="flex flex-wrap justify-between gap-3">
          <div>
            <h2 className="flex items-center gap-2 font-medium text-slate-200">
              <HardDriveIcon className="h-4 w-4" />
              {health?.message || "Storage managed automatically"}
            </h2>
            <p className="mt-1 text-sm text-slate-400">
              {snapshots.length} snapshots · {formatBytes(allocated)} allocated
            </p>
          </div>
          {free?.mounted && (
            <p className="text-sm text-slate-300">
              {formatBytes(free.available_bytes)} free of {formatBytes(free.total_bytes)}
            </p>
          )}
        </div>
        {free?.mounted && (
          <div
            className="h-2 overflow-hidden rounded-full bg-white/10"
            role="meter"
            aria-label="Storage used"
            aria-valuemin={0}
            aria-valuemax={100}
            aria-valuenow={Math.round(usage)}
          >
            <div className={`h-full ${color}`} style={{ width: `${usage}%` }} />
          </div>
        )}
        {!!oldest.length && (
          <p className="text-sm text-slate-400">
            Snapshot dates: {formatDate(oldest[0].created_unix)} –{" "}
            {formatDate(oldest[oldest.length - 1].created_unix)}
          </p>
        )}
        <details className="group text-sm text-slate-400">
          <summary className="flex cursor-pointer list-none items-center gap-1.5 py-1 text-slate-300 [&::-webkit-details-marker]:hidden">
            <ChevronRightIcon className="h-4 w-4 transition-transform group-open:rotate-90" />
            How shared storage works
          </summary>
          <p className="mt-2">
            Old snapshots are removed automatically when space is needed. Snapshots share blocks, so
            removing one may free very little. The estimate below applies to deleting that snapshot
            and all older snapshots. Manual deletion is optional.
          </p>
        </details>
      </section>
      {error && (
        <p
          role="alert"
          className="rounded-xl border border-red-400/20 bg-red-400/10 p-3 text-sm text-red-300"
        >
          {error}
        </p>
      )}
      <div className={`sticky top-0 z-20 flex flex-wrap items-center justify-between gap-3 rounded-2xl border px-3 py-2 backdrop-blur ${preview ? "border-red-400/30 bg-[#20151b]" : "border-transparent bg-[#0a1117]/95"}`}>
        <p id="snapshot-delete-preview" role="status" aria-live="polite" className={`text-sm ${preview ? "text-red-200" : "text-slate-400"}`}>
          {preview ? `${preview.entries.length} ${preview.entries.length === 1 ? "snapshot" : "snapshots"} would be deleted${preview.estimate === null ? " · space estimate unavailable" : ` · ~${formatBytes(preview.estimate)} freed`}` : "Sizes show the space freed by deleting a snapshot and everything older"}
        </p>
        <SelectMenu label="Sort snapshots" value={sort} onChange={value => { setHoverPreview(null); setFocusPreview(null); setSort(value); try { localStorage.setItem(SORT_KEY, value) } catch { /* not remembered */ } }} align="end" options={[{ value: "oldest", label: "Oldest first" }, { value: "newest", label: "Newest first" }]} />
      </div>
      <LiveRow onSnapshotTaken={onSnapshotTaken} reloadKey={liveReload} />
      <VerifyBanner progress={verification} onAsked={() => { setVerifyAsked(true); void refresh() }} />
      {loading ? (
        <p role="status" className="p-8 text-slate-400">
          Loading snapshots…
        </p>
      ) : !visible.length ? (
        <p className="glass-card p-8 text-center text-slate-400">No snapshots on this device.</p>
      ) : (
        <ul className="glass-card divide-y divide-white/10 overflow-hidden">
          {visible.slice(0, rows).map((s) => (
            <li key={s.id} data-snapshot-id={s.id} data-delete-preview={previewIds.has(s.id) || undefined}
              className={`flex flex-wrap items-center justify-between gap-3 border-l-2 px-4 py-3 transition-colors ${previewIds.has(s.id) ? "border-l-red-400 bg-red-500/10 shadow-[inset_0_0_20px_rgba(239,68,68,0.04)]" : "border-l-transparent"}`}>
              <div className="min-w-0 flex-1 sm:min-w-48">
                <p className="flex flex-wrap items-center gap-2 text-sm font-medium text-slate-200">
                  {formatDate(s.created_unix)}
                  {bothDrives && (
                    <span className={`${tagClass} border-white/10 bg-white/5 text-slate-400`}>{s.store === "usb" ? "USB drive" : "SD card"}</span>
                  )}
                  <ArchiveTag archive={s.archive} open={openTag === s.id} onToggle={() => setOpenTag(openTag === s.id ? null : s.id)} />
                  {s.archive?.ready_to_delete && (
                    <RowTag tone="border-white/10 bg-white/5 text-slate-400" title={READY_TO_DELETE}
                      open={openTag === s.id} onToggle={() => setOpenTag(openTag === s.id ? null : s.id)}>
                      Deleting after next archive
                    </RowTag>
                  )}
                </p>
                {archiveReason(s.archive) && openTag !== s.id && <p className="mt-1 text-xs text-slate-300">{archiveReason(s.archive)}</p>}
                {s.archive && openTag === s.id && (
                  <ul aria-label="What this tag means" className="mt-2 space-y-1 rounded-lg bg-white/5 px-3 py-2 text-xs text-slate-300">
                    {archiveDetails(s.archive, formatDate).map((line) => <li key={line}>{line}</li>)}
                  </ul>
                )}
                <p className="mt-1 text-xs text-slate-400">
                  {s.id} ·{" "}
                  {s.cumulative_reclaim_bytes === null
                    ? pending
                      ? "Measuring space…"
                      : "Estimate unavailable"
                    : `~${formatBytes(s.cumulative_reclaim_bytes)} for this + ${s.older_count} older`}
                </p>
              </div>
              <button
                className={`${buttonClass} shrink-0 sm:hidden`}
                disabled={deleting}
                aria-label={`Delete ${s.id}…`}
                onClick={() => askDelete(s, false, true)}
              >
                <DeleteIcon className="h-4 w-4" />
                Delete…
              </button>
              <div className="hidden flex-wrap gap-2 sm:flex">
                <button
                  className={buttonClass}
                  disabled={deleting}
                  aria-label={`Delete only ${s.id}`}
                  onMouseEnter={() => setHoverPreview({ id: s.id, through: false })}
                  onMouseLeave={() => setHoverPreview(null)}
                  onFocus={() => setFocusPreview({ id: s.id, through: false })}
                  onBlur={() => setFocusPreview(null)}
                  aria-describedby="snapshot-delete-preview"
                  onClick={() => askDelete(s, false)}
                >
                  <DeleteIcon className="h-4 w-4" />
                  Delete only this
                </button>
                {s.older_count > 0 && (
                  <button
                    className={buttonClass}
                    disabled={deleting}
                    aria-label={`Delete through ${s.id}`}
                    aria-describedby="snapshot-delete-preview"
                    onMouseEnter={() => setHoverPreview({ id: s.id, through: true })}
                    onMouseLeave={() => setHoverPreview(null)}
                    onFocus={() => setFocusPreview({ id: s.id, through: true })}
                    onBlur={() => setFocusPreview(null)}
                    onClick={() => askDelete(s, true)}
                  >
                    Delete through this date
                  </button>
                )}
              </div>
            </li>
          ))}
          {visible.length > rows && (
            <li>
              <button type="button" onClick={() => setRows(rows + PAGE_ROWS)} className="w-full py-3 text-center text-sm text-slate-300 hover:bg-white/5">
                Show more · {rows} of {visible.length}
              </button>
            </li>
          )}
        </ul>
      )}
      {deletion && (
        <Modal
          title={deletion.chooseFor ? "Delete snapshots?" : deletion.through ? "Delete through this date?" : "Delete this snapshot?"}
          onClose={() => setDeletion(null)}
          dismissable={!deleting}
          footer={
            <div className="flex justify-end gap-2">
              <button className={buttonClass} disabled={deleting} onClick={() => setDeletion(null)}>
                Cancel
              </button>
              <button
                className="rounded-xl bg-red-600 px-4 py-2 text-sm font-medium text-white disabled:opacity-50"
                disabled={deleting || confirmBlocked}
                onClick={() => void confirmDelete()}
              >
                {deleting
                  ? `${completed} / ${deletion.entries.length} removed`
                  : "Delete permanently"}
              </button>
            </div>
          }
        >
          {deletion.chooseFor && (
            <fieldset disabled={deleting} className="mb-3 space-y-1">
              <legend className="sr-only">What to delete</legend>
              {[{ through: false, label: "Only this one" }, { through: true, label: `This and all older (${selectionFor(deletion.chooseFor, true).entries.length})` }].map((choice) => (
                <label key={String(choice.through)} className="flex min-h-10 cursor-pointer items-center gap-2.5 rounded-lg px-1 text-sm text-slate-200">
                  <input type="radio" name="delete-which" className="h-4 w-4 accent-red-500" checked={deletion.through === choice.through}
                    onChange={() => { if (deletion.chooseFor) askDelete(deletion.chooseFor, choice.through, true) }} />
                  {choice.label}
                </label>
              ))}
            </fieldset>
          )}
          <p className="text-sm text-slate-200">
            {deletion.entries.length} {deletion.entries.length === 1 ? "snapshot" : "snapshots"}{" "}
            selected.
          </p>
          <p className="mt-2 text-sm text-slate-400">
            {formatDate(deletion.entries[0].created_unix)}
            {deletion.entries.length > 1
              ? ` – ${formatDate(deletion.entries[deletion.entries.length - 1].created_unix)}`
              : ""}
          </p>
          <p className="mt-3 text-sm text-slate-300">
            {deletion.estimate === null
              ? "Reclaimed space depends on blocks shared with remaining snapshots."
              : `Estimated space freed: ${formatBytes(deletion.estimate)}.`}
          </p>
          {unverifiedSelected > 0 && (
            <div className="mt-3 space-y-2 rounded-xl border border-amber-400/30 bg-amber-400/10 p-3">
              <p className="text-sm text-amber-300">
                {unverifiedSelected} of the selected {deletion.entries.length === 1 ? "snapshot is" : "snapshots are"} not
                fully verified on the archive server. Their footage may not be anywhere else.
              </p>
              <label className="block text-xs text-amber-200">
                Type {UNVERIFIED_DELETE_WORD} to delete them anyway
                <input
                  aria-label="Confirm deleting unverified snapshots"
                  className="mt-1 block w-full rounded-lg border border-white/10 bg-black/30 px-3 py-2 text-sm text-slate-100"
                  value={confirmWord}
                  disabled={deleting}
                  autoComplete="off"
                  onChange={(event) => setConfirmWord(event.target.value)}
                />
              </label>
            </div>
          )}
          <p className="mt-3 text-sm text-red-300">
            Footage stored only in these snapshots will be lost. This cannot be undone. Live dashcam
            files are unaffected.
          </p>
          {deleting && <ProgressActivityIcon className="mt-3 h-5 w-5 animate-spin" />}
        </Modal>
      )}
    </div>
  )
}
