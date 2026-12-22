import { useCallback, useEffect, useRef, useState } from "react"
import { CachedIcon } from "@/components/icons"
import { Callout, RowButton, RowError, RowSwitch, SettingRow } from "@/components/settings/rows/SettingsRows"
import { SelectMenu } from "@/components/ui/SelectMenu"
import { useConfigDraft, useSetting } from "@/lib/settings/configDraft"
import {
  camWarning, estimateBackingGiB, is24h, largeFat32Warning, otherDrivesGiB, recording24hChange, recording24hFits, recording24hNote,
} from "@/lib/setup/camSize"
import { storageError } from "@/lib/setup/validation"
import { useSettingsShell } from "@/pages/settings/shellContext"
import { InputRow, SizeRow, SwitchRow } from "./controls"

interface BlockDevice {
  path: string
  name: string
  size_gb: string
  model: string
}

/** "Drives the car sees": the drive sizes, the data drive and the filesystem. */
export function CarDrives() {
  const { draft } = useConfigDraft()
  const { status } = useSettingsShell()
  const music = (draft.MUSIC_SIZE ?? "").replace(/[^0-9]/g, "")
  const rsync = draft.ARCHIVE_SYSTEM === "rsync"
  const devices = useBlockDevices()
  const chosen = devices.list.find((device) => device.path === draft.DATA_DRIVE)
  const backingGiB = estimateBackingGiB(chosen?.size_gb, Number(status?.total_space) || undefined)
  const otherGiB = otherDrivesGiB(draft)
  const cam = draft.CAM_SIZE ?? ""
  // With a removable USB drive, this drive is the one on the SD card.
  const removable = ["true", "yes", "1", "on"].includes((draft.REMOVABLE_USB_DRIVE ?? "").toLowerCase()) && !draft.DATA_DRIVE
  return (
    <>
      {!removable && <Recording24hRow backingGiB={backingGiB} otherGiB={otherGiB} />}
      <SizeRow settingKey="CAM_SIZE" label={removable ? "SD fallback size" : "Dashcam"} readOnly={removable} defaultVal="40" warning={camWarning(cam) ?? largeFat32Warning(cam, draft.USE_EXFAT)}
        note={recording24hNote(cam, backingGiB, otherGiB)} error={storageError(draft)} />
      <SizeRow settingKey="MUSIC_SIZE" label="Music" defaultVal="" placeholder="Off" />
      {music && <InputRow settingKey="MUSIC_SHARE_NAME" label="Music share" placeholder={rsync ? "/mnt/user/music" : "Music"} />}
      <SizeRow settingKey="LIGHTSHOW_SIZE" label="LightShow" defaultVal="" placeholder="Off" />
      <SizeRow settingKey="BOOMBOX_SIZE" label="Boombox" defaultVal="" placeholder="Off" />
      {removable && (
        <p className="border-t border-white/[0.06] px-3.5 py-2 text-[11.5px] text-slate-500">
          Used while the removable USB drive is away. Its size can&apos;t be changed in this mode: setup keeps the SD drive you have.
        </p>
      )}
      <DataDriveRow devices={devices} />
      <SwitchRow settingKey="USE_EXFAT" label="Use ExFAT filesystem" fallback="false" />
    </>
  )
}

/**
 * The 24-hour recording switch: offered when a 1100 GB dashcam drive and
 * its snapshot room fit on the data drive, or when it is already on.
 */
function Recording24hRow({ backingGiB, otherGiB }: { backingGiB: number | undefined; otherGiB: number }) {
  const cam = useSetting("CAM_SIZE")
  const exfat = useSetting("USE_EXFAT")
  const [before, setBefore] = useState<string | undefined>(undefined)
  const on = is24h(cam.value)
  if (!on && !recording24hFits(backingGiB, otherGiB)) return null
  const toggle = (next: boolean) => {
    if (next) setBefore(cam.value)
    const change = recording24hChange(next, before ?? (is24h(cam.saved) ? undefined : cam.saved))
    cam.set(change.CAM_SIZE)
    if (change.USE_EXFAT) exfat.set(change.USE_EXFAT)
  }
  return (
    <SettingRow id="recording-24h" label="24-hour recording" changed={on !== is24h(cam.saved)}
      hint="Tesla software 2026.14 or later keeps up to 24 hours of recent clips on a drive of 1 TB or more. Sets the dashcam drive to 1100 GB with exFAT; the rest of the data drive holds snapshots.">
      <RowSwitch label="24-hour recording" checked={on} disabled={!cam.ready} onChange={toggle} />
    </SettingRow>
  )
}

interface Devices {
  list: BlockDevice[]
  loading: boolean
  error: string | null
  refresh: () => void
}

function useBlockDevices(): Devices {
  const [list, setList] = useState<BlockDevice[]>([])
  const [loading, setLoading] = useState(true)
  const [error, setError] = useState<string | null>(null)
  const request = useRef<AbortController | null>(null)

  const fetchDevices = useCallback(() => {
    request.current?.abort()
    const controller = new AbortController()
    request.current = controller
    return fetch("/api/system/block-devices", { signal: controller.signal })
      .then(async (response) => {
        if (!response.ok) throw new Error("Could not read storage devices. Try Refresh.")
        const data = await response.json()
        if (!Array.isArray(data) || !data.every((device) => typeof device.path === "string" && typeof device.name === "string")) {
          throw new Error("Could not read storage devices. Try Refresh.")
        }
        if (!controller.signal.aborted) { setList(data); setError(null) }
      })
      .catch((failure) => { if (!controller.signal.aborted) setError(failure instanceof Error ? failure.message : "Could not read storage devices.") })
      .finally(() => { if (!controller.signal.aborted) setLoading(false) })
  }, [])

  useEffect(() => { void fetchDevices(); return () => request.current?.abort() }, [fetchDevices])

  return { list, loading, error, refresh: () => { setLoading(true); setError(null); void fetchDevices() } }
}

function DataDriveRow({ devices: { list: devices, loading, error, refresh } }: { devices: Devices }) {
  const drive = useSetting("DATA_DRIVE")
  const value = drive.value
  // Setup wipes a drive when one is newly chosen.
  const wipes = !!value && value !== drive.saved
  return (
    <SettingRow settingKey="DATA_DRIVE" label="External data drive"
      below={(error || wipes) && <div className="space-y-2">
        {error && <RowError>{error}</RowError>}
        {wipes && <Callout tone="amber">WARNING: The selected drive will be wiped.</Callout>}
      </div>}>
      <SelectMenu size="row" label="External data drive" value={value} disabled={!drive.ready} onChange={drive.set}
        options={[
          { value: "", label: "None (use SD card)" },
          ...(value && !devices.some((device) => device.path === value) ? [{ value, label: `${value} (configured)` }] : []),
          ...devices.map((device) => ({ value: device.path, label: device.name })),
        ]} />
      <RowButton disabled={loading} onClick={refresh}>
        <CachedIcon className={loading ? "h-3.5 w-3.5 animate-spin" : "h-3.5 w-3.5"} />
        Refresh
      </RowButton>
    </SettingRow>
  )
}
