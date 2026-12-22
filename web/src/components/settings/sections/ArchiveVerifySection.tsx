import { useEffect, useState } from "react"
import { Link } from "react-router-dom"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { RowButton, RowError, RowSwitch, SettingRow } from "@/components/settings/rows/SettingsRows"
import { InfoButton } from "@/components/ui/InfoButton"

type VerifyMode = "full" | "basic"

const MODE_OPTIONS: { value: VerifyMode; label: string }[] = [
  { value: "full", label: "Quick" },
  { value: "basic", label: "Basic" },
]

const PARALLEL_OPTIONS = ["4", "8", "16", "32", "64", "126"] as const
type ParallelOption = (typeof PARALLEL_OPTIONS)[number]

interface ArchiveVerifySettings {
  verify: boolean
  auto_delete: boolean
  trust_unconfirmed?: boolean
  /** "basic": size and frames; "full": SHA-256 when available, else the quick check. */
  mode?: VerifyMode
  /** Clips checked at once, 1-126. */
  parallel?: number
  archive_system: string
  recent_clips_archived: boolean
}

/** Settings for SHA-256 verification of archived clips and the optional
 *  auto-delete of snapshots verified twice, drawn as rows of the
 *  "Archive verification" group. archiveloop reads both from
 *  sentryusb.conf at every archive cycle, so changes apply without a restart.
 *  Row ids match footage.rows.ts. */
export function ArchiveVerifySection() {
  const [settings, setSettings] = useState<ArchiveVerifySettings | null>(null)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [verifyNow, setVerifyNow] = useState<{ busy: boolean; message: string | null; failed: boolean }>({ busy: false, message: null, failed: false })

  useEffect(() => {
    let active = true
    fetch("/api/archive-verify/settings")
      .then(async (response) => {
        if (!response.ok) throw new Error()
        return response.json()
      })
      .then((data) => { if (active) setSettings(data) })
      .catch(() => { if (active) setError("Could not load archive verification settings. Reload to try again.") })
    return () => { active = false }
  }, [])

  async function save(change: Partial<Pick<ArchiveVerifySettings, "verify" | "auto_delete" | "trust_unconfirmed" | "mode" | "parallel">>) {
    setSaving(true)
    setError(null)
    try {
      const response = await fetch("/api/archive-verify/settings", {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(change),
      })
      const data = await response.json().catch(() => null)
      if (!response.ok) throw new Error(data?.error ?? "save failed")
      setSettings(data)
    } catch {
      setError("Could not save archive verification settings. Try again.")
    } finally {
      setSaving(false)
    }
  }

  async function runVerifyNow() {
    setVerifyNow({ busy: true, message: null, failed: false })
    try {
      const response = await fetch("/api/archive-verify/now", { method: "POST" })
      const data = await response.json().catch(() => null)
      if (!response.ok) throw new Error(data?.error ?? "Could not start verification. Try again.")
      setVerifyNow({ busy: false, message: data?.message ?? "Verifying now.", failed: false })
    } catch (e) {
      setVerifyNow({ busy: false, message: e instanceof Error ? e.message : "Could not start verification. Try again.", failed: true })
    }
  }

  const noArchive = settings?.archive_system === "none"
  const mountedShare = settings?.archive_system === "cifs" || settings?.archive_system === "nfs"
  const mode: VerifyMode = settings?.mode === "basic" ? "basic" : "full"
  const locked = !settings || saving || !settings.verify
  return (
    <>
      <SettingRow
        id="archive-verify"
        label="Verify archived clips"
        hint={noArchive ? "Set up an archive server to use verification." : "Compare each clip on the archive server with the Pi’s copy (SHA-256)."}
        below={error && <RowError>{error}</RowError>}
      >
        <InfoButton title="Archive verification">
          <p>
            After each archive, SentryUSB computes a SHA-256 checksum of every clip it sent, once from the
            copy on the Pi and once from the copy on the archive server, and compares them. Snapshots whose
            clips all match are tagged “Verified on archive” on the Snapshots page.
          </p>
          <p>
            A clip whose server copy doesn’t match or is missing is sent again on the next archive. A
            mismatched server copy is renamed with a “.mismatch” suffix, never deleted.
          </p>
          <p>
            Checking runs after the car has its USB drive back. Over rsync the server computes the checksums
            itself. On a mounted share (SMB/NFS) the Pi uses Sentry Manager's checksum record when it's there,
            and otherwise the quick check; it doesn't download whole clips again.
          </p>
        </InfoButton>
        <RowSwitch
          label="Verify archived clips"
          checked={!!settings?.verify}
          disabled={!settings || saving || noArchive}
          onChange={(verify) => void save({ verify })}
        />
      </SettingRow>
      <SettingRow
        id="archive-verify-delete"
        label="Delete snapshots once verified twice"
        hint="Frees space on the Pi after the archive server has every clip."
      >
        <InfoButton title="Delete verified snapshots">
          <p>
            A snapshot is deleted from the Pi only when every clip in it has matched the archive server’s
            copy twice, with the second check at least an hour after the first. “Verify now” does both checks
            one after the other, without that hour.
          </p>
          <ul className="list-disc space-y-2 pl-5">
            <li>The newest snapshot is always kept.</li>
            <li>
              A snapshot holding any clip from a folder that isn’t archived is kept
              {settings && !settings.recent_clips_archived ? " (Recent Clips aren’t archived on this device, so snapshots with them are kept)" : ""}.
            </li>
            <li>
              Deleting waits for the snapshot lock, so it never runs while a snapshot is being taken, linked
              or cleaned up, and each snapshot is re-checked just before it’s deleted.
            </li>
          </ul>
          <p>This cannot be undone. The archive server then holds the only copy of that footage.</p>
        </InfoButton>
        <RowSwitch
          label="Delete snapshots once verified twice"
          checked={!!settings?.auto_delete}
          disabled={!settings || saving || noArchive || !settings.verify}
          onChange={(auto_delete) => void save({ auto_delete })}
        />
      </SettingRow>
      <SettingRow
        id="archive-verify-now"
        label="Verify now"
        hint={settings?.auto_delete
          ? "Check archived clips twice now, without archiving, then delete snapshots verified twice."
          : "Turn on “Delete snapshots once verified twice” to use this."}
        below={verifyNow.message && (verifyNow.failed
          ? <RowError>{verifyNow.message}</RowError>
          : <p className="t-xs text-[11.5px]" role="status">{verifyNow.message}{" "}
              <Link to="/snapshots" className="whitespace-nowrap text-blue-400 hover:text-blue-300">See progress</Link></p>)}
      >
        <RowButton
          kind="primary"
          disabled={!settings || saving || noArchive || !settings.verify || !settings.auto_delete || verifyNow.busy}
          onClick={() => void runVerifyNow()}
        >
          {verifyNow.busy ? "Starting…" : "Verify now"}
        </RowButton>
      </SettingRow>
      {mountedShare && (
        <SettingRow
          id="archive-verify-mode"
          label="Verification method"
          hint={mode === "basic"
            ? "Fastest: compares size and frames. Well under a second per clip."
            : "SHA-256 from Sentry Manager's record when it's there, else size, frame index and video samples."}
        >
          <InfoButton title="Quick or basic verification">
            <p>
              <strong>Quick</strong> compares SHA-256 checksums when Sentry Manager's checksum record is on the share,
              and reads nothing back. Clips without a record line yet wait for Sentry Manager, up to 24 hours, and
              are then checked by the quick check: the clip's size, its frame index (the MP4 "moov" box, so frame
              count and frame rate must match) and four 64 KB samples of the video, about 300 KB per clip. A
              cut-off or truncated copy can't pass; damage confined to video between the samples can, and Sentry
              Manager checks the clips it receives itself.
            </p>
            <p>
              <strong>Basic</strong> compares each clip's size and its frame index on the Pi and on the server: the video
              codec, the number of frames, the duration and the size of every frame. It reads the index only, usually
              well under 100 KB per clip, so a clip takes well under a second to check. It doesn't wait for Sentry
              Manager, and the Pi doesn't hash clips ahead of time. A clip Sentry Manager re-encoded passes when its
              frame count and duration match the original, or when it has one frame more or fewer and the same
              duration (Sentry Manager keeps the timing when the car's encoder skipped a frame).
            </p>
            <p>
              A cut-off, missing or rewritten copy can't pass the basic check. Damage that leaves every frame's
              size unchanged (bit rot inside the video) can, so a basic match is weaker than a checksum. Basic
              matches count toward auto-delete like full ones.
            </p>
          </InfoButton>
          <RowSegmented<VerifyMode>
            label="Verification method"
            options={MODE_OPTIONS}
            value={mode}
            onChange={(next) => { if (next !== mode) void save({ mode: next }) }}
            disabled={locked}
          />
        </SettingRow>
      )}
      {mountedShare && (
        <SettingRow id="archive-verify-parallel" label="Clips checked at once">
          <InfoButton title="Clips checked at once">
            <p>
              Checking a clip is mostly waiting for the archive server to answer, so the Pi checks several clips at
              the same time. More at once finishes sooner and uses more of the network and the server.
            </p>
            <p>
              Lower it if the Pi or the archive server is sluggish while verification runs. Above 32 uses more
              memory (several hundred MB at 126), so use it on a Pi with 4 GB or more.
            </p>
            <p>Saved as ARCHIVE_VERIFY_PARALLEL in sentryusb.conf (1 to 126, default 32).</p>
          </InfoButton>
          <RowSegmented<ParallelOption>
            label="Clips checked at once"
            options={PARALLEL_OPTIONS.map((v) => ({ value: v, label: v }))}
            value={String(settings?.parallel ?? 32)}
            onChange={(next) => { if (Number(next) !== settings?.parallel) void save({ parallel: Number(next) }) }}
            disabled={locked}
          />
        </SettingRow>
      )}
      <SettingRow
        id="archive-verify-trust"
        label="Trust Sentry Manager's earlier conversions"
        hint="Count clips it re-encoded before they could be checked as verified."
      >
        <InfoButton title="Earlier conversions">
          <p>
            Sentry Manager now records each original clip's SHA-256 before it re-encodes it, so the Pi can verify
            converted clips by checksum. Clips it converted before that, without the Pi having checked them first,
            can't be verified this way: the original is gone. They show as "unconfirmed", and snapshots holding them
            are never deleted automatically.
          </p>
          <p>
            Turn this on to count those clips as verified, relying on Sentry Manager's own conversion checks for them.
            It only affects clips already marked unconfirmed; new conversions are still checked by checksum.
          </p>
        </InfoButton>
        <RowSwitch
          label="Trust Sentry Manager's earlier conversions"
          checked={!!settings?.trust_unconfirmed}
          disabled={!settings || saving || noArchive || !settings.verify}
          onChange={(trust_unconfirmed) => void save({ trust_unconfirmed })}
        />
      </SettingRow>
    </>
  )
}
