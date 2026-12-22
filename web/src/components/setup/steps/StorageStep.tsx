import { useState, useEffect, useCallback, useRef } from "react"
import { CachedIcon, HardDriveIcon } from "@/components/icons"
import type { StepProps } from "../SetupWizard"
import { SelectMenu } from "@/components/ui/SelectMenu"
import { SizeInput } from "../SizeInput"
import {
  camWarning, estimateBackingGiB, is24h, largeFat32Warning, otherDrivesGiB, recording24hChange, recording24hFits, recording24hNote,
} from "@/lib/setup/camSize"

interface BlockDevice {
  path: string
  name: string
  size_gb: string
  model: string
}

export function StorageStep({ data, onChange }: StepProps) {
  const [devices, setDevices] = useState<BlockDevice[]>([])
  const [loadingDevices, setLoadingDevices] = useState(true)
  const [devicesError, setDevicesError] = useState<string | null>(null)
  const devicesRequest = useRef<AbortController | null>(null)

  const fetchDevices = useCallback(() => {
    devicesRequest.current?.abort()
    const controller = new AbortController()
    devicesRequest.current = controller
    return fetch("/api/system/block-devices", { signal: controller.signal })
      .then(async response => {
        if (!response.ok) throw new Error("Could not read storage devices. Try Refresh.")
        const data = await response.json()
        if (!Array.isArray(data) || !data.every(device => typeof device.path === "string" && typeof device.name === "string")) throw new Error("Could not read storage devices. Try Refresh.")
        if (!controller.signal.aborted) { setDevices(data); setDevicesError(null) }
      })
      .catch(error => { if (!controller.signal.aborted) setDevicesError(error instanceof Error ? error.message : "Could not read storage devices.") })
      .finally(() => { if (!controller.signal.aborted) setLoadingDevices(false) })
  }, [])

  useEffect(() => { void fetchDevices(); return () => devicesRequest.current?.abort() }, [fetchDevices])

  // The data partition's size, once mounted (re-running setup).
  const [mountedTotal, setMountedTotal] = useState<number | undefined>(undefined)
  useEffect(() => {
    const controller = new AbortController()
    fetch("/api/backingfiles/free-space", { signal: controller.signal })
      .then(response => response.ok ? response.json() : null)
      .then(body => { if (!controller.signal.aborted && body?.mounted && typeof body.total_bytes === "number") setMountedTotal(body.total_bytes) })
      .catch(() => {})
    return () => controller.abort()
  }, [])

  const camRaw = data.CAM_SIZE ?? ""
  const chosenDevice = devices.find(device => device.path === data.DATA_DRIVE)
  const backingGiB = estimateBackingGiB(chosenDevice?.size_gb, mountedTotal)
  const otherGiB = otherDrivesGiB(data)
  const recording24h = is24h(camRaw)
  const offer24h = recording24h || recording24hFits(backingGiB, otherGiB)
  const [camBefore24h, setCamBefore24h] = useState<string | undefined>(undefined)
  const set24h = (on: boolean) => {
    if (on) setCamBefore24h(camRaw)
    for (const [key, value] of Object.entries(recording24hChange(on, camBefore24h))) onChange(key, value)
  }

  return (
    <div className="space-y-6">
      <div className="flex items-center gap-2">
        <HardDriveIcon className="h-4 w-4 text-blue-400" />
        <h3 className="text-sm font-semibold uppercase tracking-wider text-slate-400">
          Drive Sizes
        </h3>
      </div>

      <p className="text-xs text-slate-500">
        Configure the size of each USB drive partition. Choose TB, GB or MB per drive.
        Use a high-quality SD card with enough capacity for the drive sizes you choose. The remaining space is used for snapshots.
      </p>

      {offer24h && (
        <label className="flex cursor-pointer items-start gap-3 rounded-lg border border-blue-500/20 bg-blue-500/5 p-4">
          <input
            type="checkbox"
            checked={recording24h}
            onChange={(e) => set24h(e.target.checked)}
            className="mt-0.5 h-4 w-4 rounded border-white/20 bg-white/5 accent-blue-500"
          />
          <span>
            <span className="block text-sm font-medium text-slate-200">24-hour recording</span>
            <span className="mt-1 block text-xs text-slate-400">
              Tesla software 2026.14 or later keeps up to 24 hours of recent clips on a USB drive of 1 TB or more
              (about 1 hour on small drives). This sets the dashcam drive to 1100 GB (just over 1 TB) with exFAT and
              leaves the rest of the data drive for snapshots. Needs a data drive of about 1.5 TB or more.
            </span>
          </span>
        </label>
      )}

      <div className="grid gap-3">
        <SizeInput
          label="Dashcam Size"
          field="CAM_SIZE"
          data={data}
          onChange={onChange}
          defaultVal="40"
          hint="Storage for TeslaCam recordings (~7-10 GB per hour). Do NOT use your entire drive — leave room for snapshots so recent clips save properly."
          warning={camWarning(camRaw) ?? largeFat32Warning(camRaw, data.USE_EXFAT ?? "true")}
          note={recording24hNote(camRaw, backingGiB, otherGiB)}
        />
        <SizeInput
          label="Music"
          field="MUSIC_SIZE"
          data={data}
          onChange={onChange}
          defaultVal=""
          hint="Optional. Leave empty for no music drive."
        />
        {(data.MUSIC_SIZE ?? "").replace(/[^0-9]/g, "") && (
          <div className="rounded-lg border border-white/5 bg-white/[0.02] p-4">
            <div className="mb-2">
              <label className="text-sm font-medium text-slate-300">Music Share Name</label>
              <span className="ml-2 text-xs text-slate-600">(optional)</span>
            </div>
            <input
              type="text"
              value={data.MUSIC_SHARE_NAME ?? ""}
              onChange={(e) => onChange("MUSIC_SHARE_NAME", e.target.value)}
              placeholder={(data.ARCHIVE_SYSTEM ?? "cifs") === "rsync" ? "/mnt/user/music" : "e.g. Music or Media/Music"}
              className="w-full rounded-lg border border-white/10 bg-white/5 px-3 py-2 text-sm text-slate-100 placeholder-slate-600 outline-none transition focus:border-blue-500/50 focus:ring-1 focus:ring-blue-500/25"
            />
            <p className="mt-1 text-xs text-slate-600">
              {(data.ARCHIVE_SYSTEM ?? "cifs") === "rsync"
                ? "The absolute path to your music folder on the rsync server (e.g. /mnt/user/music). Leave empty to skip music syncing."
                : "The share name on your Archive Server where your music is stored. Leave empty to skip music syncing — the drive will be created but not auto-synced."}
            </p>
          </div>
        )}
        <SizeInput
          label="LightShow"
          field="LIGHTSHOW_SIZE"
          data={data}
          onChange={onChange}
          defaultVal=""
          hint="Optional. Leave empty for no lightshow drive."
        />
        <SizeInput
          label="Boombox"
          field="BOOMBOX_SIZE"
          data={data}
          onChange={onChange}
          defaultVal=""
          hint="Optional. Leave empty for no boombox drive."
        />
      </div>

      {/* Data Drive */}
      <div>
        <label className="mb-1 block text-sm font-medium text-slate-300">
          External Data Drive
        </label>
        <div className="flex gap-2">
          <SelectMenu label="External data drive" fullWidth value={data.DATA_DRIVE ?? ""} onChange={value => onChange("DATA_DRIVE", value)}
            options={[
              { value: "", label: "None (use SD card)" },
              ...(data.DATA_DRIVE && !devices.some(device => device.path === data.DATA_DRIVE) ? [{ value: data.DATA_DRIVE, label: `${data.DATA_DRIVE} (configured)` }] : []),
              ...devices.map(device => ({ value: device.path, label: device.name })),
            ]} />
          <button
            type="button"
            onClick={() => { setLoadingDevices(true); setDevicesError(null); void fetchDevices() }}
            disabled={loadingDevices}
            className="flex items-center gap-1.5 rounded-lg border border-white/10 bg-white/5 px-3 py-2 text-xs font-medium text-slate-300 transition-colors hover:bg-white/10 disabled:opacity-50"
          >
            <CachedIcon className={`h-3.5 w-3.5 ${loadingDevices ? "animate-spin" : ""}`} />
            Refresh
          </button>
        </div>
        {devicesError && <p role="alert" className="mt-2 text-xs text-rose-300">{devicesError}</p>}
        <p className="mt-1 text-xs text-slate-600">
          Optional. Use an external USB or NVMe drive instead of the SD card.
          <span className="font-medium text-amber-400"> WARNING: The selected drive will be wiped.</span>
        </p>
        {!data.DATA_DRIVE && (
          <p className="mt-1 text-xs text-slate-600">
            Want a USB drive you can unplug any time? Leave this on None. When setup is done, open Settings, Footage &amp; archive,
            Removable USB drive. The car then records on the USB drive, and on the SD card while it is away.
          </p>
        )}
      </div>

      {/* ExFAT toggle */}
      <label className="flex cursor-pointer items-center gap-2">
        <input
          type="checkbox"
          checked={(data.USE_EXFAT ?? "true") === "true"}
          onChange={(e) =>
            onChange("USE_EXFAT", e.target.checked ? "true" : "false")
          }
          className="h-4 w-4 rounded border-white/20 bg-white/5 accent-blue-500"
        />
        <span className="text-sm text-slate-300">Use ExFAT filesystem</span>
      </label>
    </div>
  )
}
