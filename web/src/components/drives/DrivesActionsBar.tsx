import { DROPDOWN_SURFACE, DROPDOWN_TRIGGER, DROPDOWN_OPTION } from "@/components/ui/dropdownStyles"
import { useEffect, useRef, useState } from "react"
import {
  CachedIcon,
  DeleteIcon,
  DownloadIcon,
  ExpandMoreIcon,
  PlayArrowIcon,
  ProgressActivityIcon,
  SettingsRemoteIcon,
  UploadIcon,
} from "@/components/icons"
import { Link } from "react-router-dom"
import { cn } from "@/lib/utils"
import { api } from "@/lib/api"
import { processProgressText, processResultText, type ProcessResult } from "@/lib/driveProcessing"
import { wsClient } from "@/lib/ws"
import {
  deleteAllDrives,
  triggerProcessNew,
  triggerReprocessAll,
  triggerSummonCheck,
  uploadDriveData,
} from "@/api/drives"

interface DrivesActionsBarProps {
  onChanged: () => void
}

export function DrivesActionsBar({ onChanged }: DrivesActionsBarProps) {
  const [processMenuOpen, setProcessMenuOpen] = useState(false)
  const [processing, setProcessing] = useState(false)
  const [backendProcessing, setBackendProcessing] = useState(false)
  const [progress, setProgress] = useState<{ current: number; total: number; eta?: number | null } | null>(null)
  const [result, setResult] = useState<ProcessResult | null>(null)
  const [importing, setImporting] = useState(false)
  const [deleting, setDeleting] = useState(false)
  const [confirmingDelete, setConfirmingDelete] = useState(false)
  // Phones: Export, Import and Delete all are behind More.
  const [moreOpen, setMoreOpen] = useState(false)
  const [error, setError] = useState<string | null>(null)

  const menuRef = useRef<HTMLDivElement>(null)
  const moreRef = useRef<HTMLDivElement>(null)
  const fileInputRef = useRef<HTMLInputElement>(null)

  // Keep inline parent callbacks from restarting the status subscription.
  const onChangedRef = useRef(onChanged)
  useEffect(() => {
    onChangedRef.current = onChanged
  })

  // Jobs outlive the trigger request and may start elsewhere. WebSocket events
  // drive status, with visible-page polling as a dropped-event fallback.
  useEffect(() => {
    let mounted = true
    // Seen running here: only then is its end worth a line.
    let seen = false
    const ended = (next: ProcessResult | null) => {
      setBackendProcessing(false)
      setProgress(null)
      if (next) setResult(next)
      seen = false
      onChangedRef.current()
    }
    const check = () =>
      api
        .getDriveStatus()
        .then((s) => {
          if (!mounted) return
          setBackendProcessing(s.running)
          setProgress(s.running && (s.process_total ?? 0) > 0
            ? { current: s.process_current ?? 0, total: s.process_total!, eta: s.process_eta_seconds } : null)
          if (s.running) { seen = true; setResult(null) }
          // It ended while the live connection was down.
          else if (seen) ended(processResultText({ status: "complete" }))
        })
        .catch(() => {})
    check()
    const unsubProcess = wsClient.subscribe("drive_process", (data) => {
      if (!mounted) return
      const msg = data as { status: string; current?: number; processed?: number; total?: number; eta_seconds?: number | null; errorCount?: number; errors?: string[]; error?: string }
      if (msg.status === "started" || msg.status === "progress") {
        setBackendProcessing(true)
        setResult(null)
        seen = true
        if (msg.status === "progress" && msg.total) setProgress({ current: msg.current ?? msg.processed ?? 0, total: msg.total, eta: msg.eta_seconds })
      } else if (msg.status === "complete" || msg.status === "error") ended(processResultText(msg))
      else if (msg.status === "cancelled") ended({ text: "Processing was cancelled.", failed: false })
    })
    const unsubSummon = wsClient.subscribe("summon_check", (data) => {
      if (!mounted) return
      const msg = data as { status: string; updatedRoutes?: number }
      if (msg.status === "complete") ended({
        text: msg.updatedRoutes ? `Summon scan done: ${msg.updatedRoutes.toLocaleString()} ${msg.updatedRoutes === 1 ? "clip" : "clips"} updated.` : "Summon scan done: nothing new found.",
        failed: false,
      })
    })
    const interval = setInterval(() => {
      if (!document.hidden) check()
    }, 5000)
    return () => {
      mounted = false
      clearInterval(interval)
      unsubProcess()
      unsubSummon()
    }
  }, [])

  useEffect(() => {
    if (!processMenuOpen && !moreOpen) return
    const onDoc = (e: MouseEvent) => {
      if (!menuRef.current?.contains(e.target as Node)) setProcessMenuOpen(false)
      if (!moreRef.current?.contains(e.target as Node)) setMoreOpen(false)
    }
    document.addEventListener("mousedown", onDoc)
    return () => document.removeEventListener("mousedown", onDoc)
  }, [processMenuOpen, moreOpen])

  const runProcess = async (mode: "new" | "all" | "summon") => {
    setProcessMenuOpen(false)
    setProcessing(true)
    setError(null)
    setResult(null)
    try {
      if (mode === "new") await triggerProcessNew()
      else if (mode === "summon") await triggerSummonCheck()
      else await triggerReprocessAll()
      // Reflect accepted asynchronous work immediately.
      setBackendProcessing(true)
      // Refresh results when the user returns.
      window.setTimeout(onChanged, 2000)
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setProcessing(false)
    }
  }

  const runImport = async (file: File) => {
    setImporting(true)
    setError(null)
    try {
      await uploadDriveData(file)
      onChanged()
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setImporting(false)
      if (fileInputRef.current) fileInputRef.current.value = ""
    }
  }

  const runDelete = async () => {
    setDeleting(true)
    setError(null)
    try {
      await deleteAllDrives()
      setConfirmingDelete(false)
      onChanged()
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e))
    } finally {
      setDeleting(false)
    }
  }

  return (
    <>
      <div className="flex flex-wrap items-center gap-2">
        <div ref={menuRef} className="relative" onKeyDown={event => { if (event.key === "Escape" && processMenuOpen) { event.stopPropagation(); setProcessMenuOpen(false); event.currentTarget.querySelector("button")?.focus() } }}>
          <button
            type="button"
            disabled={processing || backendProcessing}
            aria-expanded={processMenuOpen}
            onClick={() => setProcessMenuOpen((o) => !o)}
            className={DROPDOWN_TRIGGER}
          >
            {processing || backendProcessing ? (
              <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" />
            ) : (
              <CachedIcon className="h-3.5 w-3.5" />
            )}
            {processing || backendProcessing ? "Processing" : "Process"}
            {!(processing || backendProcessing) && (
              <ExpandMoreIcon className="h-3 w-3" />
            )}
          </button>
          {processMenuOpen && !(processing || backendProcessing) && (
            <div className={`absolute right-0 z-50 mt-1 w-60 p-1.5 ${DROPDOWN_SURFACE}`}>
              <MenuItem
                icon={<PlayArrowIcon className="h-3.5 w-3.5 text-emerald-400" />}
                title="Process new drives"
                hint="Extract GPS from unprocessed clips"
                onClick={() => runProcess("new")}
              />
              <MenuItem
                icon={<CachedIcon className="h-3.5 w-3.5 text-amber-400" />}
                title="Reprocess all drives"
                hint="Re-extract every existing clip on disk"
                onClick={() => runProcess("all")}
              />
              <MenuItem
                icon={<SettingsRemoteIcon className="h-3.5 w-3.5 text-violet-400" />}
                title="Scan for Summon drives"
                hint="Re-read slow clips for summon evidence"
                onClick={() => runProcess("summon")}
              />
            </div>
          )}
        </div>

        <a
          href="/api/drives/data/download"
          className="hidden sm:inline-flex items-center gap-1.5 rounded-lg border border-white/10 bg-white/[0.03] px-3 py-1.5 text-xs font-medium text-slate-200 transition-colors hover:bg-white/[0.06]"
        >
          <DownloadIcon className="h-3.5 w-3.5" /> Export
        </a>

        <button
          type="button"
          disabled={importing}
          onClick={() => fileInputRef.current?.click()}
          className="hidden sm:inline-flex items-center gap-1.5 rounded-lg border border-white/10 bg-white/[0.03] px-3 py-1.5 text-xs font-medium text-slate-200 transition-colors hover:bg-white/[0.06] disabled:opacity-50"
        >
          {importing ? (
            <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" />
          ) : (
            <UploadIcon className="h-3.5 w-3.5" />
          )}
          {importing ? "Importing…" : "Import"}
        </button>
        <input
          ref={fileInputRef}
          type="file"
          accept=".json"
          className="hidden"
          onChange={(e) => {
            const f = e.target.files?.[0]
            if (f) runImport(f)
          }}
        />

        <button
          type="button"
          disabled={processing || importing || deleting}
          onClick={() => setConfirmingDelete(true)}
          className="hidden sm:inline-flex items-center gap-1.5 rounded-lg border border-rose-400/30 bg-rose-500/10 px-3 py-1.5 text-xs font-medium text-rose-200 transition-colors hover:bg-rose-500/20 disabled:opacity-50"
        >
          <DeleteIcon className="h-3.5 w-3.5" /> Delete all
        </button>

        <div ref={moreRef} className="relative sm:hidden" onKeyDown={event => { if (event.key === "Escape" && moreOpen) { event.stopPropagation(); setMoreOpen(false); event.currentTarget.querySelector("button")?.focus() } }}>
          <button type="button" aria-expanded={moreOpen} aria-label="More drive actions" onClick={() => setMoreOpen((o) => !o)} className={DROPDOWN_TRIGGER}>
            {importing ? <><ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Importing…</> : <>More <ExpandMoreIcon className="h-3 w-3" /></>}
          </button>
          {moreOpen && (
            <div className={`absolute right-0 z-50 mt-1 w-60 p-1.5 ${DROPDOWN_SURFACE}`}>
              <a href="/api/drives/data/download" onClick={() => setMoreOpen(false)} className={`${DROPDOWN_OPTION} w-full`}>
                <DownloadIcon className="h-3.5 w-3.5" /> Export drive data
              </a>
              <button type="button" disabled={importing} onClick={() => { setMoreOpen(false); fileInputRef.current?.click() }} className={`${DROPDOWN_OPTION} w-full`}>
                <UploadIcon className="h-3.5 w-3.5" /> Import drive data
              </button>
              <div className="mt-1.5 border-t border-white/10 pt-1.5">
                <button type="button" disabled={processing || importing || deleting} onClick={() => { setMoreOpen(false); setConfirmingDelete(true) }} className={`${DROPDOWN_OPTION} w-full text-rose-200`}>
                  <DeleteIcon className="h-3.5 w-3.5" /> Delete all drives
                </button>
              </div>
            </div>
          )}
        </div>
      </div>

      {(error || result || (backendProcessing && progress)) && (
        <div className="w-full space-y-1.5 text-xs">
          {error && <p role="alert" className="text-rose-300">{error}</p>}
          {backendProcessing && progress ? (
            <>
              <p className="tabular-nums text-slate-300">{processProgressText(progress.current, progress.total, progress.eta)}</p>
              <div className="h-1 overflow-hidden rounded-full bg-white/10" role="progressbar" aria-label="Processing clips" aria-valuemin={0} aria-valuemax={100}
                aria-valuenow={Math.round((progress.current / progress.total) * 100)}>
                <div className="h-full bg-blue-400" style={{ width: `${Math.min(100, (progress.current / progress.total) * 100)}%` }} />
              </div>
            </>
          ) : result && (
            <p role="status" className={cn("flex items-center gap-2", result.failed ? "text-amber-300" : "text-emerald-300")}>
              <span>{result.text}{result.failed && <> <Link to="/logs" className="text-blue-400 hover:text-blue-300">Open Logs</Link></>}</span>
              <button type="button" onClick={() => setResult(null)} className="rounded px-1.5 py-0.5 text-slate-400 hover:bg-white/5 hover:text-slate-200">Dismiss</button>
            </p>
          )}
        </div>
      )}

      {confirmingDelete && (
        <div className="fixed inset-0 z-[2000] flex items-center justify-center bg-black/60 backdrop-blur-sm">
          <div className="w-full max-w-sm rounded-2xl border border-white/10 bg-slate-950 p-6 shadow-2xl">
            <h3 className="text-base font-semibold text-slate-100">Delete all drives?</h3>
            <p className="mt-2 text-xs leading-relaxed text-slate-400">
              This permanently removes every route, processed file record, and drive tag from the database. The action cannot be undone.
            </p>
            <p className="mt-2 text-[11px] text-slate-500">
              Tip: export your data first if you want a backup.
            </p>
            <div className="mt-5 flex items-center justify-end gap-2">
              <button
                type="button"
                disabled={deleting}
                onClick={() => setConfirmingDelete(false)}
                className="rounded-lg border border-white/10 bg-white/[0.03] px-4 py-1.5 text-xs font-medium text-slate-300 hover:bg-white/[0.06] disabled:opacity-50"
              >
                Cancel
              </button>
              <button
                type="button"
                disabled={deleting}
                onClick={runDelete}
                className={cn(
                  "inline-flex items-center gap-1.5 rounded-lg px-4 py-1.5 text-xs font-medium text-white transition-colors disabled:opacity-50",
                  "bg-rose-600 hover:bg-rose-500",
                )}
              >
                {deleting ? (
                  <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" />
                ) : (
                  <DeleteIcon className="h-3.5 w-3.5" />
                )}
                {deleting ? "Deleting…" : "Delete everything"}
              </button>
            </div>
          </div>
        </div>
      )}
    </>
  )
}

interface MenuItemProps {
  icon: React.ReactNode
  title: string
  hint: string
  onClick: () => void
}

function MenuItem({ icon, title, hint, onClick }: MenuItemProps) {
  return (
    <button
      type="button"
      onClick={onClick}
      className={`${DROPDOWN_OPTION} w-full items-start`}
    >
      <span className="mt-0.5">{icon}</span>
      <span>
        <span className="block font-medium">{title}</span>
        <span className="block text-[10px] text-slate-500">{hint}</span>
      </span>
    </button>
  )
}
