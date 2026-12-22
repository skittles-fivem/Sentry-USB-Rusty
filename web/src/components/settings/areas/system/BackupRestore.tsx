import { useEffect, useRef, useState } from "react"
import { ProgressActivityIcon } from "@/components/icons"
import { Callout, RowButton, RowError, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { configDraft, pendingChanges, useConfigDraft, usePref } from "@/lib/settings/configDraft"
import { responseError } from "@/lib/file-upload"
import { importedSettings, parseConfFile } from "@/lib/setup/confFile"
import { cn } from "@/lib/utils"
import { downloadConfFile } from "./confFile"
import { SubItem } from "./parts"

// Config backups on the Pi (the old Config Backup card), plus the setup
// wizard's "Import existing config" and backup-file upload, and the
// sentryusb.conf download.

interface BackupEntry {
  date: string
  timestamp: string
  location: string
  size: number
  filename: string
}

/** What a restore would put back: a backup on the Pi, or a file from this computer. */
type RestoreSource =
  | { kind: "list"; backup: BackupEntry }
  | { kind: "file"; text: string; date: string; timestamp?: string }

const INLINE_CAP = 5

function longDate(timestamp: string): string {
  return new Date(timestamp).toLocaleDateString(undefined, { weekday: "short", month: "short", day: "numeric", year: "numeric" })
}

async function readList(): Promise<BackupEntry[]> {
  const list: unknown = await fetch("/api/system/backups").then((reply) => reply.json())
  return Array.isArray(list) ? list : []
}

/** Asks the archive server itself, which can take a while. */
async function readServerList(): Promise<{ backups: BackupEntry[]; reached: boolean }> {
  try {
    const reply = await fetch("/api/system/backups?server=1").then((response) => response.json())
    return { backups: Array.isArray(reply?.backups) ? reply.backups : [], reached: reply?.server !== "unreachable" }
  } catch {
    return { backups: [], reached: false }
  }
}

/** Both lists, newest first; a day on both is the archive server's. */
function mergeBackups(local: BackupEntry[], server: BackupEntry[]): BackupEntry[] {
  const byDate = new Map([...local, ...server].map((backup) => [backup.date, backup]))
  return [...byDate.values()].sort((a, b) => b.date.localeCompare(a.date))
}

export function BackupRestore({ version, hostname, onRunSetup, setupBusy = false }: {
  version: string | null
  hostname: string | null
  /** Starts a setup run, which applies the restored settings. */
  onRunSetup?: () => void
  setupBusy?: boolean
}) {
  const location = usePref("backup_location")
  const { status: storeStatus, stageMany, original, draft } = useConfigDraft()
  const ready = storeStatus === "ready"
  const [backups, setBackups] = useState<BackupEntry[]>([])
  const [loaded, setLoaded] = useState(false)
  /** What the archive server said about its backups. */
  const [server, setServer] = useState<"asking" | "ok" | "unreachable">("asking")
  /** Why the archive server's copy of the last backup is missing. */
  const [backupError, setBackupError] = useState<string | null>(null)
  const [showAll, setShowAll] = useState(false)
  const [backupState, setBackupState] = useState<"idle" | "loading" | "success" | "error">("idle")
  const [restoreState, setRestoreState] = useState<"idle" | "confirm" | "restoring" | "success" | "error">("idle")
  const [source, setSource] = useState<RestoreSource | null>(null)
  /** The Pi's own words; stays until dismissed. */
  const [restoreError, setRestoreError] = useState<string | null>(null)
  const [restoreResult, setRestoreResult] = useState<{ date: string; hostname: string; failed: string[] } | null>(null)
  const [uploadError, setUploadError] = useState<string | null>(null)
  const [imported, setImported] = useState<{ fileName: string; count: number } | null>(null)
  const [exportError, setExportError] = useState<string | null>(null)
  const confInput = useRef<HTMLInputElement>(null)
  const backupInput = useRef<HTMLInputElement>(null)
  const idleTimer = useRef<ReturnType<typeof setTimeout> | undefined>(undefined)
  useEffect(() => () => clearTimeout(idleTimer.current), [])

  useEffect(() => {
    let active = true
    readList()
      .then((list) => { if (active) setBackups((old) => mergeBackups(list, old)) })
      .catch(() => {})
      .finally(() => { if (active) setLoaded(true) })
    void readServerList().then(({ backups: found, reached }) => {
      if (!active) return
      setBackups((old) => mergeBackups(old, found))
      setServer(reached ? "ok" : "unreachable")
    })
    return () => { active = false }
  }, [])

  async function backupNow() {
    setBackupState("loading")
    setBackupError(null)
    try {
      const response = await fetch("/api/system/backup?force=1", { method: "POST" })
      const reply = await response.json().catch(() => null)
      if (!response.ok) throw new Error(reply?.error || "Backup failed")
      if (reply?.partial) setBackupError(`Saved on the Pi, but not on the archive server: ${reply.error}`)
      setBackupState(reply?.partial ? "error" : "success")
      const list = await readList().catch(() => [])
      setBackups((old) => mergeBackups(old, list))
      if (!reply?.partial) {
        const { backups: found, reached } = await readServerList()
        setBackups((old) => mergeBackups(old, found))
        setServer(reached ? "ok" : "unreachable")
      }
    } catch (error) {
      setBackupError((error instanceof Error && error.message) || "Backup failed")
      setBackupState("error")
    }
    idleTimer.current = setTimeout(() => setBackupState("idle"), 3000)
  }

  function clearRestore() {
    setRestoreState("idle")
    setRestoreError(null)
    setSource(null)
    setRestoreResult(null)
  }

  function askRestore(next: RestoreSource) {
    setUploadError(null)
    setImported(null)
    setSource(next)
    setRestoreError(null)
    setRestoreState("confirm")
  }

  async function restore() {
    if (!source) return
    setRestoreState("restoring")
    try {
      let body: string
      if (source.kind === "list") {
        const backupRes = await fetch(`/api/system/backup/${source.backup.date}?location=${source.backup.location}`)
        if (!backupRes.ok) throw new Error(await responseError(backupRes, "The backup could not be read"))
        body = JSON.stringify(await backupRes.json())
      } else {
        body = source.text
      }
      const restoreRes = await fetch("/api/system/restore", { method: "POST", headers: { "Content-Type": "application/json" }, body })
      if (!restoreRes.ok) throw new Error(await responseError(restoreRes, "Restore failed"))
      const result = await restoreRes.json()
      setRestoreResult({ date: result.date || (source.kind === "file" ? source.date : source.backup.date), hostname: result.hostname, failed: Array.isArray(result.failed) ? result.failed : [] })
      setRestoreState("success")
      // The Pi's settings and preferences are now the backup's.
      void configDraft.load()
    } catch (error) {
      // A TypeError is the browser's: no answer, so the restore may have happened.
      setRestoreError(error instanceof TypeError ? "The Pi did not answer, so the restore may not have finished. Check the settings, or try again."
        : (error instanceof Error && error.message) || "Restore failed. Try again.")
      setRestoreState("error")
      // It can fail after the settings were written.
      void configDraft.load()
    }
  }

  async function pickBackupFile(file: File) {
    if (backupInput.current) backupInput.current.value = ""
    setUploadError(null)
    setImported(null)
    if (!file.name.endsWith(".json")) {
      setUploadError("Please select a .json backup file")
      return
    }
    const text = await file.text()
    let backupData: Record<string, unknown>
    try {
      backupData = JSON.parse(text)
    } catch {
      setUploadError("File is not valid JSON")
      return
    }
    if (!backupData.version || !backupData.config) {
      setUploadError("Invalid backup file — missing version or config data")
      return
    }
    const timestamp = typeof backupData.timestamp === "string" && !isNaN(Date.parse(backupData.timestamp)) ? backupData.timestamp : undefined
    askRestore({ kind: "file", text, date: (backupData.date as string) || "uploaded file", timestamp })
  }

  function pickConfFile(file: File) {
    if (confInput.current) confInput.current.value = ""
    if (!file.name.endsWith(".conf")) {
      setImported(null)
      setUploadError("Please select a .conf file")
      return
    }
    const reader = new FileReader()
    reader.onload = (event) => {
      const text = event.target?.result as string
      if (!text) return
      const settings = importedSettings(parseConfFile(text), original)
      // Staged, not saved: the changes wait in the pending bar for review.
      stageMany(settings)
      setUploadError(null)
      clearRestore()
      setImported({ fileName: file.name, count: pendingChanges(original, { ...draft, ...settings }).length })
    }
    reader.readAsText(file)
  }

  async function download() {
    setExportError(null)
    try {
      await downloadConfFile(version, hostname)
    } catch {
      setExportError("Could not export configuration. Please try again.")
    }
  }

  const visible = showAll ? backups : backups.slice(0, INLINE_CAP)
  const hidden = backups.length - INLINE_CAP
  const restoring = restoreState === "restoring"
  const confirmDate = source?.kind === "list" ? longDate(source.backup.timestamp)
    : source?.timestamp ? longDate(source.timestamp) : source?.date

  // Asked for at the end of a long list, the answer must not open off screen.
  const feedbackBox = useRef<HTMLDivElement>(null)
  const sourceDate = source?.kind === "list" ? source.backup.date : source?.date
  useEffect(() => {
    if (restoreState !== "idle") feedbackBox.current?.scrollIntoView?.({ block: "nearest" })
  }, [restoreState, sourceDate])

  const restoreFeedback = restoreState === "confirm" && source ? (
    <Callout tone="amber" title="Confirm Restore">
      This will overwrite your current configuration with the backup from{" "}
      <span className="text-slate-200">{confirmDate}</span>. SSH keys, BLE pairing, and notification credentials will
      also be restored. You will need to run setup afterward to apply changes.
      <div className="mt-2.5 flex gap-2">
        <RowButton onClick={clearRestore}>Cancel</RowButton>
        <RowButton kind="primary" onClick={() => { void restore() }}>Restore Config</RowButton>
      </div>
    </Callout>
  ) : restoreState === "success" && restoreResult ? (
    <Callout tone={restoreResult.failed.length ? "amber" : "green"} title={restoreResult.failed.length ? "Config partly restored" : "Config Restored"}>
      {restoreResult.failed.length > 0 && <>Could not restore: {restoreResult.failed.join(", ")}. </>}
      Backup from {restoreResult.date} has been restored{restoreResult.hostname ? ` (${restoreResult.hostname})` : ""}.
      Run setup to apply the restored configuration.
      <div className="mt-2.5 flex gap-2">
        {onRunSetup && (
          <RowButton kind="primary" disabled={setupBusy} onClick={() => { clearRestore(); onRunSetup() }}>Run setup now</RowButton>
        )}
        <RowButton onClick={clearRestore}>Done</RowButton>
      </div>
    </Callout>
  ) : restoreState === "error" ? (
    <div className="flex items-start justify-between gap-2">
      <RowError>{restoreError}</RowError>
      <RowButton onClick={clearRestore}>Dismiss</RowButton>
    </div>
  ) : restoring ? (
    <p role="status" className="flex items-center gap-1.5 text-xs text-slate-400">
      <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Restoring…
    </p>
  ) : null

  const feedback = restoreFeedback && <div ref={feedbackBox} className="scroll-my-4">{restoreFeedback}</div>

  return (
    <SettingsGroup title="Backup & restore">
      <SettingRow settingKey="backup_location" label="Keep backups on"
        hint={location.value === "ssd" ? "Lost if the Pi's card or drive fails" : undefined}>
        <RowSegmented label="Keep backups on" value={location.value === "ssd" ? "ssd" : "archive"} disabled={!location.ready}
          onChange={(next) => { void location.set(next) }}
          options={[{ value: "archive", label: "Archive server" }, { value: "ssd", label: "This Pi" }]} />
      </SettingRow>

      <SettingRow id="backups">
        {loaded && backups.length === 0 && server !== "unreachable" ? (
          <p className="py-1 text-center text-xs text-slate-500">
            {server === "asking" ? "Looking on the archive server…" : "No backups yet. Backups are created automatically after each archive."}
          </p>
        ) : (
          <div className={cn("flex w-full flex-col gap-1.5", showAll && "max-h-72 overflow-y-auto")}>
            {visible.map((backup) => (
              <div key={backup.date} className="flex flex-col gap-1.5">
              <SubItem title={longDate(backup.timestamp)}
                detail={<>
                  {new Date(backup.timestamp).toLocaleTimeString(undefined, { hour: "2-digit", minute: "2-digit" })}
                  {" · "}{backup.location === "archive" ? "Archive server" : "This Pi"}
                  {" · "}{(backup.size / 1024).toFixed(1)} KB
                </>}>
                {restoring && source?.kind === "list" && source.backup.date === backup.date
                  ? <ProgressActivityIcon className="h-4 w-4 animate-spin text-blue-400" />
                  : <RowButton disabled={restoring} onClick={() => askRestore({ kind: "list", backup })}>Restore</RowButton>}
              </SubItem>
              {source?.kind === "list" && source.backup.date === backup.date && feedback}
              </div>
            ))}
            {server === "unreachable" && (
              <p className="t-xs">Backups on the archive server can’t be listed right now. A backup file can be restored with Restore from file.</p>
            )}
          </div>
        )}
      </SettingRow>

      <SettingRow id="backup-actions"
        below={(imported || uploadError || exportError || backupError || source?.kind === "file") && (
          <div className="flex flex-col gap-2">
            {source?.kind === "file" && feedback}
            {backupError && (
              <div className="flex items-start justify-between gap-2">
                <RowError>{backupError}</RowError>
                <RowButton onClick={() => setBackupError(null)}>Dismiss</RowButton>
              </div>
            )}
            {imported && (
              <Callout tone={imported.count ? "amber" : "green"} title={imported.fileName}>
                {imported.count === 0 ? "No changes: the Pi already has these settings."
                  : `${imported.count} change${imported.count !== 1 ? "s" : ""} ready. Review & apply to save ${imported.count !== 1 ? "them" : "it"}.`}
              </Callout>
            )}
            {uploadError && <RowError>{uploadError}</RowError>}
            {exportError && <RowError>{exportError}</RowError>}
          </div>
        )}>
        <div className="flex flex-wrap gap-2">
          <RowButton kind="primary" onClick={() => { void backupNow() }} disabled={backupState === "loading"}>
            {backupState === "loading" ? "Backing up…" : backupState === "success" ? "Backed up" : backupState === "error" ? "Failed" : "Back up now"}
          </RowButton>
          {hidden > 0 && (
            <RowButton onClick={() => setShowAll((value) => !value)}>{showAll ? "Show less" : `Show all (${backups.length})`}</RowButton>
          )}
          <RowButton disabled={!ready} onClick={() => confInput.current?.click()}>Import .conf</RowButton>
          <RowButton disabled={restoring} onClick={() => backupInput.current?.click()}>Restore from file</RowButton>
          <RowButton onClick={() => { void download() }}>Download sentryusb.conf</RowButton>
        </div>
        <input ref={confInput} type="file" accept=".conf" className="hidden" aria-hidden tabIndex={-1}
          onChange={(event) => { const file = event.target.files?.[0]; if (file) pickConfFile(file) }} />
        <input ref={backupInput} type="file" accept=".json" className="hidden" aria-hidden tabIndex={-1}
          onChange={(event) => { const file = event.target.files?.[0]; if (file) void pickBackupFile(file) }} />
      </SettingRow>
    </SettingsGroup>
  )
}
