import { useCallback, useEffect, useMemo, useRef, useState } from "react"
import { OpenInNewIcon, VideocamIcon } from "@/components/icons"
import ClipPlayer from "@/components/viewer/ClipPlayer"
import ClipsPanel from "@/components/viewer/ClipsPanel"
import ViewerNotice from "@/components/viewer/ViewerNotice"
import { CATEGORIES } from "@/components/viewer/clipEvents"
import { useArchiving } from "@/hooks/useArchiving"
import { useClipsRefresh } from "@/hooks/useClipsRefresh"
import type { ClipSet } from "@/hooks/useClipPlayer"
import type { ClipEntry, ClipGroup } from "@/lib/api"
import { momentPosition } from "@/lib/clipEvent"
import { estimateSegmentSeconds, parseEventTime } from "@/lib/clipTime"
import { piPath } from "@/lib/downloads"
import { responseError } from "@/lib/file-upload"

const CLIPS_PAGE_SIZE = 20
// The most the Pi answers at once.
const CLIPS_MAX = 200
const TAB_KEY = "viewer-tab"
const FOOTAGE_GONE = "This footage is no longer on the Pi. It may be on the archive."

function rememberedTab(): string {
  try {
    const saved = localStorage.getItem(TAB_KEY)
    if (saved && (CATEGORIES as readonly string[]).includes(saved)) return saved
  } catch { /* not remembered */ }
  return "RecentClips"
}

/** The clock time in `/viewer?at=2026-12-22T12:31:05`, which a drive's page links to. */
function askedTime(): number | null {
  return parseEventTime(new URLSearchParams(window.location.search).get("at") ?? undefined)
}

const dayOf = (ms: number) => new Date(ms).toISOString().slice(0, 10)
const DAY_MS = 86_400_000

async function fetchClips(category: string, query: string, signal?: AbortSignal): Promise<ClipGroup[]> {
  const response = await fetch(`/api/clips?category=${category}&${query}`, { signal })
  if (!response.ok) throw new Error(await responseError(response, "Couldn't load clips"))
  const data: unknown = await response.json()
  if (!Array.isArray(data)) throw new Error("Couldn't load clips")
  return data as ClipGroup[]
}

/** A fresh first page, with the older clips that were already loaded kept below it. */
function mergeNewest(old: ClipGroup | undefined, fresh: ClipGroup): ClipGroup {
  const last = fresh.clips.at(-1)?.date
  const older = last && fresh.hasMore ? (old?.clips ?? []).filter((c) => c.date < last) : []
  return older.length > 0 ? { ...fresh, clips: [...fresh.clips, ...older], hasMore: old?.hasMore } : fresh
}

// One ClipSet per minute: the minute's start time and each camera's file.
function groupByTimestamp(files: string[], basePath: string): ClipSet[] {
  const map = new Map<string, Record<string, string>>()
  for (const f of files) {
    const match = f.match(/^(.+)-(front|back|left_repeater|right_repeater|left_pillar|right_pillar)\.mp4$/)
    if (!match) continue
    const [, ts, cam] = match
    if (!map.has(ts)) map.set(ts, {})
    map.get(ts)![cam] = `${basePath}/${f}`
  }
  return Array.from(map.entries())
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([timestamp, cameras]) => ({ timestamp, cameras }))
}

// The clip viewer, laid out like Sentry Studio's player: the cameras fill the
// window, the clip browser floats over them and folds away, and the controls
// are one slim row.
export default function Viewer() {
  const [groups, setGroups] = useState<ClipGroup[]>([])
  const [loading, setLoading] = useState(true)
  const [loadingMore, setLoadingMore] = useState(false)
  const [askedMs] = useState(askedTime)
  const [category, setCategory] = useState(() => (askedMs === null ? rememberedTab() : "RecentClips"))
  const [loadError, setLoadError] = useState<string | null>(null)
  // Set when the footage a drive's page asked for is not here.
  const [askedGone, setAskedGone] = useState<string | null>(null)
  const [openedAt, setOpenedAt] = useState<number | null>(null)
  const [deleteError, setDeleteError] = useState<string | null>(null)
  const [selectedClip, setSelectedClip] = useState<ClipEntry | null>(null)
  const [panelOpen, setPanelOpen] = useState(true)
  const [metric, setMetric] = useState(false)

  // Archiving shares the Pi's Wi-Fi with the video; warn while it runs.
  // Hiding the notice lasts until that archive finishes.
  const { archiving, etaSeconds } = useArchiving()
  const [noticeHidden, setNoticeHidden] = useState(false)
  if (!archiving && noticeHidden) setNoticeHidden(false)
  const archivingNotice = archiving && !noticeHidden ? { etaSeconds } : null
  const hideNotice = useCallback(() => setNoticeHidden(true), [])

  // Load unit from setup config (DRIVE_MAP_UNIT set in wizard)
  useEffect(() => {
    fetch("/api/setup/config")
      .then((r) => r.json())
      .then((cfg) => {
        const entry = cfg.DRIVE_MAP_UNIT
        if (entry) {
          const val = typeof entry === "object" ? (entry.active ? entry.value : null) : entry
          if (val !== null) setMetric(val === "km")
        }
      })
      .catch(() => {})
  }, [])

  // Fetch clips for the open category only.
  const shownCount = useRef(0)
  useEffect(() => { shownCount.current = groups.find((g) => g.name === category)?.clips.length ?? 0 })
  const loadClips = useCallback(async (signal?: AbortSignal) => {
    const limit = Math.min(CLIPS_MAX, Math.max(CLIPS_PAGE_SIZE, shownCount.current))
    try {
      const data = await fetchClips(category, `limit=${limit}`, signal)
      if (signal?.aborted) return
      setLoadError(null)
      setGroups((prev) => [
        ...prev.filter((g) => g.name !== category),
        ...data.map((g) => mergeNewest(prev.find((old) => old.name === g.name), g)),
      ])
    } catch {
      // The clips already shown stay; the message is for a list that is empty.
      if (!signal?.aborted) setLoadError("Couldn't load clips. Check that the Pi is on and reachable.")
    }
    if (!signal?.aborted) setLoading(false)
  }, [category])

  const { fresh, readAt: freshReadAt, note: freshNote, load: loadFresh, request: getNewest } = useClipsRefresh(() => void loadClips())
  const refreshing = fresh?.refreshing === true
  useEffect(() => {
    const controller = new AbortController()
    void Promise.resolve().then(() => loadClips(controller.signal))
    const onVisible = () => {
      if (document.hidden) return
      void loadClips(controller.signal)
      void loadFresh()
    }
    document.addEventListener("visibilitychange", onVisible)
    return () => { controller.abort(); document.removeEventListener("visibilitychange", onVisible) }
  }, [loadClips, loadFresh])
  // Asked once, then only while a snapshot is being taken.
  useEffect(() => {
    void Promise.resolve().then(loadFresh)
    if (!refreshing) return
    const timer = setInterval(() => { if (!document.hidden) void loadFresh() }, 5000)
    return () => clearInterval(timer)
  }, [loadFresh, refreshing])

  // Opened from a drive: find that day's clips and start at that minute.
  useEffect(() => {
    if (askedMs === null) return
    const controller = new AbortController()
    const find = async () => {
      // A minute that began before midnight is under the day before.
      for (const day of new Set([dayOf(askedMs), dayOf(askedMs - 90_000)])) {
        const before = dayOf(Date.parse(`${day}T00:00:00Z`) + DAY_MS)
        const data = await fetchClips("RecentClips", `limit=1&before=${before}`, controller.signal)
        const clip = data[0]?.clips.find((c) => c.date === day)
        const stamps = clip ? groupByTimestamp(clip.files, clip.path).map((set) => set.timestamp) : []
        if (!clip || !momentPosition(askedMs, stamps, estimateSegmentSeconds(stamps))) continue
        if (controller.signal.aborted) return
        setSelectedClip(clip)
        setOpenedAt(askedMs)
        setPanelOpen(false)
        return
      }
      if (!controller.signal.aborted) setAskedGone(FOOTAGE_GONE)
    }
    find().catch(() => { if (!controller.signal.aborted) setAskedGone("Couldn't look for this footage. Reload to try again.") })
    return () => controller.abort()
  }, [askedMs])

  // The clips older than those loaded; the first of them, for the Older button.
  function loadMoreClips(): Promise<ClipEntry | undefined> {
    const group = groups.find((g) => g.name === category)
    const lastClip = group?.clips[group.clips.length - 1]
    if (!group?.hasMore || !lastClip) return Promise.resolve(undefined)
    setLoadingMore(true)
    return fetchClips(category, `limit=${CLIPS_PAGE_SIZE}&before=${lastClip.date}`)
      .then((data) => {
        const more = data.find((g) => g.name === category)
        if (more) {
          setGroups((prev) => prev.map((g) => (
            g.name === category ? { ...g, clips: [...g.clips, ...more.clips.filter((c) => !g.clips.some((have) => have.date === c.date))], hasMore: more.hasMore } : g
          )))
        }
        setLoadingMore(false)
        return more?.clips.find((c) => !group.clips.some((have) => have.date === c.date))
      })
      .catch(() => { setLoadingMore(false); return undefined })
  }

  // The Newer and Older buttons.
  const places = useRef<Record<string, number>>({})
  const playing = useRef<string | null>(null)
  useEffect(() => { playing.current = selectedClip?.path ?? null })
  async function stepClip(by: -1 | 1) {
    const clips = groups.find((g) => g.name === category)?.clips ?? []
    const at = clips.findIndex((c) => c.date === selectedClip?.date)
    if (at < 0) return
    const next = clips[at + by]
    if (next) { selectClip(next); return }
    if (by < 0) return
    const from = selectedClip?.path
    const older = await loadMoreClips()
    // Something else may have been picked while the page loaded.
    if (older && playing.current === from) selectClip(older)
  }

  function changeCategory(next: string) {
    if (next !== category) setLoading(true)
    setCategory(next)
    try { localStorage.setItem(TAB_KEY, next) } catch { /* not remembered */ }
    setSelectedClip(null)
    setOpenedAt(null)
    setLoadError(null)
    setDeleteError(null)
  }

  function selectClip(clip: ClipEntry) {
    setSelectedClip(clip)
    setOpenedAt(null)
    setAskedGone(null)
    // On a phone the open panel covers the cameras; get it out of the way.
    if (window.innerWidth < 768) setPanelOpen(false)
  }

  async function deleteClip(clip: ClipEntry) {
    setDeleteError(null)
    try {
      // Delete via /mutable/TeslaCam (the snapshot-symlink tree this view
      // actually lists from), NOT /mnt/cam. /mnt/cam is the live cam-disk
      // image, which is unmounted on the Pi side whenever the USB gadget is
      // presenting it to the car — so the old path silently no-op'd in
      // normal operation while the row vanished optimistically here.
      // Matches the download button below and the Files page.
      const fullPath = `/mutable/TeslaCam/${category}/${clip.date}`
      const response = await fetch(`/api/files?path=${encodeURIComponent(fullPath)}`, { method: "DELETE" })
      if (!response.ok) throw new Error(await responseError(response, "Could not remove the clip"))
      setGroups((prev) => prev.map((g) => (
        g.name === category ? { ...g, clips: g.clips.filter((c) => c.date !== clip.date) } : g
      )))
      if (selectedClip?.date === clip.date) setSelectedClip(null)
    } catch (e) {
      setDeleteError(e instanceof Error ? e.message : "Could not remove the clip")
    }
  }

  // Recent clips are grouped by day and have no folder of their own to zip.
  const download = selectedClip && category !== "RecentClips"
    ? () => {
        window.open(`/api/files/download-zip?path=${encodeURIComponent(piPath(selectedClip.path))}`, "_blank")
      }
    : undefined

  // Pressing play folds the clip browser away so nothing covers the cameras;
  // the Clips button brings it back.
  const foldPanel = useCallback(() => setPanelOpen(false), [])

  const clipSets = useMemo(
    () => (selectedClip ? groupByTimestamp(selectedClip.files, selectedClip.path) : []),
    [selectedClip],
  )

  const panel = (
    <ClipsPanel
      open={panelOpen}
      onOpenChange={setPanelOpen}
      groups={groups}
      category={category}
      onCategory={changeCategory}
      loading={loading}
      loadingMore={loadingMore}
      onLoadMore={() => void loadMoreClips()}
      selected={selectedClip}
      onSelect={selectClip}
      onDelete={deleteClip}
      deleteError={deleteError}
      loadError={loadError}
      onRetry={() => { setLoading(true); void loadClips() }}
      fresh={fresh}
      freshReadAt={freshReadAt}
      freshNote={freshNote}
      onGetNewest={() => void getNewest()}
      placesRef={places}
      onStep={(by) => void stepClip(by)}
    />
  )

  return (
    <div className="flex min-h-[320px] flex-1 flex-col pb-2 md:pb-3">
      <h1 className="sr-only">Viewer</h1>
      {askedGone && (
        <p role="status" className="mb-2 rounded-lg border border-amber-500/25 bg-amber-500/10 px-3 py-2 text-sm text-amber-200">{askedGone}</p>
      )}
      {selectedClip && clipSets.length > 0 ? (
        <ClipPlayer
          // The day's clips can have grown since; then it starts afresh too.
          key={`${selectedClip.path}:${selectedClip.files.length}:${openedAt ?? ""}`}
          clip={selectedClip}
          clipSets={clipSets}
          metric={metric}
          onDownload={download}
          startAtMs={openedAt}
          panel={panel}
          onPlay={foldPanel}
          archiving={archivingNotice}
          onDismissArchiving={hideNotice}
        />
      ) : (
        <div className="relative flex h-full items-center justify-center overflow-hidden rounded-lg bg-black/40">
          <div className="max-w-xs px-4 text-center">
            <VideocamIcon className="mx-auto mb-3 h-14 w-14 text-slate-600" />
            <p className="text-sm font-medium text-slate-300">
              {selectedClip ? "No video files found" : "Pick a clip to watch"}
            </p>
            <p className="mt-1 text-xs text-slate-500">
              Every camera plays together, in sync. Space plays and pauses, the arrow keys skip, F is fullscreen.
            </p>
            <a
              href="https://github.com/ChadR23/Sentry-Six"
              target="_blank"
              rel="noopener noreferrer"
              className="mt-4 inline-flex items-center gap-1 text-[11px] font-medium text-blue-400 transition-colors hover:text-blue-300"
            >
              For exporting and sharing clips, try Sentry Studio <OpenInNewIcon className="h-2.5 w-2.5" />
            </a>
          </div>
          {panel}
          <ViewerNotice
            archiving={archivingNotice}
            onDismiss={hideNotice}
            className="absolute bottom-2 left-2 right-2 mx-auto max-w-xl"
          />
        </div>
      )}
    </div>
  )
}
