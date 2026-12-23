import { useEffect, useRef, useState } from "react"
import { CheckIcon, ProgressActivityIcon } from "@/components/icons"
import { Callout, RowButton, RowError, RowSwitch, SettingRow } from "@/components/settings/rows/SettingsRows"
import { Modal } from "@/components/ui/Modal"
import { SelectMenu } from "@/components/ui/SelectMenu"
import { configDraft } from "@/lib/settings/configDraft"
import {
  camSizeProblem, driveInUse, driveNotice, eventName, newDriveReady, PREPARE_STEPS, usbAction, usbDriveChanged, useDrives, type Drives, type UsbDisk,
} from "@/lib/storage/usbDrive"
import { cn, formatBytes } from "@/lib/utils"

/** "Removable USB drive": its switch, its state and actions, and its log. */
export function UsbDrive() {
  const { drives } = useDrives({ query: "?events=1", everyMs: 5000 })
  const [choosing, setChoosing] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const act = async (action: string, body?: unknown) => {
    setBusy(true)
    setError(null)
    try {
      await usbAction(action, body)
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "Could not reach the Pi.")
    } finally {
      setBusy(false)
    }
  }
  const preparing = drives?.prepare?.running === true
  const state = drives?.state
  const mode = drives?.removable_mode
  const on = mode === true
  // Preparing a drive and the switch write sentryusb.conf on the Pi: read it
  // again, so this page's settings know the mode, on or off.
  const knownMode = useRef(false)
  useEffect(() => {
    if (mode === undefined || mode === knownMode.current) return
    knownMode.current = mode
    void configDraft.load()
  }, [mode])
  const sd = drives?.stores.find((s) => s.store === "sd")
  const usb = drives?.stores.find((s) => s.store === "usb")
  // Turned off, but still connected: say when it can be unplugged.
  const letGo = !on && state?.present === true && !driveInUse(drives)
  const notice = letGo
    ? { tone: "blue" as const, title: "Recording to the SD card", text: "The USB drive is safe to unplug." }
    : newDriveReady(drives)
      ? { tone: "green" as const, title: "The USB drive is ready", text: "The car moves to it at a quiet moment." }
      : driveNotice(drives)
  const away = state && state.state !== "usb_active"
  return (
    <>
      <SettingRow id="usb-drive" label="Removable USB drive"
        hint="The car records on a USB drive you can unplug any time. While it is away, it records on the SD card."
        below={(error || drives?.unsupported || drives?.prepare?.error || preparing) && (
          <div className="space-y-2">
            {preparing && drives?.prepare && <PrepareSteps step={drives.prepare.step} elapsed={drives.prepare.elapsed_s} onSd={drives.active === "sd"} />}
            {error && <RowError>{error}</RowError>}
            {drives?.prepare?.error && <RowError>{!drives.prepare.drive_ready && "The drive could not be prepared: "}{drives.prepare.error}</RowError>}
            {drives?.unsupported && <p className="t-xs">{drives.unsupported}</p>}
          </div>
        )}>
        {drives?.prepared && (
          <RowSwitch label="Removable USB drive" checked={on} disabled={busy || preparing} onChange={(next) => void act("mode", { on: next })} />
        )}
        {drives && !drives.unsupported && (
          <RowButton disabled={busy || preparing} onClick={() => { setError(null); setChoosing(true) }}>
            {preparing ? "Setting up…" : drives.prepared ? "Use another drive" : "Set up a USB drive"}
          </RowButton>
        )}
      </SettingRow>
      {drives && (driveInUse(drives) || letGo) && (
        <SettingRow id="usb-drive-state" label="The car records on"
          hint={[
            usb && `USB drive ${state?.present ? (usb.cam_bytes ? formatBytes(usb.cam_bytes) : drives.usb_cam_size) : "not connected"}`,
            state?.temp_c != null && `${state.temp_c} °C`,
            sd?.cam_bytes != null && `SD card ${formatBytes(sd.cam_bytes)}`,
            state && `${state.dropouts_24h} ${state.dropouts_24h === 1 ? "dropout" : "dropouts"} today`,
            !!drives.waiting_files && drives.active === "sd" && `${drives.waiting_files} files on the USB drive wait to be archived`,
          ].filter(Boolean).join(" · ")}
          below={notice && <Callout tone={notice.tone} title={notice.title}>{notice.text}</Callout>}>
          <span className="text-[13px] font-medium text-slate-100">
            {state?.switching ? "Switching…" : drives.active === "usb" ? "USB drive" : "SD card"}
          </span>
          {on && drives.active === "usb" && <RowButton disabled={busy || state?.switching} onClick={() => void act("switch-to-sd")}>Switch to SD now</RowButton>}
          {on && away && state.present && drives.active === "sd" && (
            <RowButton disabled={busy || state.switching} onClick={() => void act("switch-back")}>Switch back now</RowButton>
          )}
        </SettingRow>
      )}
      {!!drives?.events?.length && <History drives={drives} />}
      {choosing && <PrepareDialog onClose={() => { setChoosing(false); usbDriveChanged() }} />}
    </>
  )
}

/** How far the Pi is with a new drive. It goes on whether or not this page is open. */
function PrepareSteps({ step, elapsed, onSd }: { step: string; elapsed?: number; onSd: boolean }) {
  const current = PREPARE_STEPS.findIndex((s) => step.startsWith(s.starts))
  return (
    <Callout tone="blue" title={elapsed === undefined ? "Setting up the USB drive" : `Setting up the USB drive, ${elapsed < 60 ? `${elapsed} s` : `${Math.floor(elapsed / 60)} min ${elapsed % 60} s`} so far`}>
      <ol className="my-1.5 space-y-1">
        {PREPARE_STEPS.map((s, i) => (
          <li key={s.starts} aria-current={i === current ? "step" : undefined}
            className={cn("flex items-center gap-2", i === current ? "font-medium text-slate-100" : i < current ? "text-slate-400" : "text-slate-500")}>
            <span className="flex h-4 w-4 shrink-0 items-center justify-center">
              {i < current ? <CheckIcon className="h-3.5 w-3.5 text-accent" /> : i === current ? <ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> : <span className="h-1 w-1 rounded-full bg-current" />}
            </span>
            {s.label}
          </li>
        ))}
      </ol>
      {onSd && "The car keeps recording on the SD card. "}You can leave this page.
    </Callout>
  )
}

function History({ drives }: { drives: Drives }) {
  const [all, setAll] = useState(false)
  const events = drives.events ?? []
  const shown = all ? events : events.slice(0, 5)
  const when = (e: { time: number }) => new Date(e.time * 1000).toLocaleString([], { month: "short", day: "numeric", hour: "2-digit", minute: "2-digit" })
  const gap = (e: { car_gap_ms?: number | null }) => e.car_gap_ms != null ? `${(e.car_gap_ms / 1000).toFixed(1)} s` : ""
  return (
    <SettingRow id="usb-drive-history" label="USB drive history" below={
      <div className={cn(all && "max-h-[50vh] overflow-y-auto")}>
        <ul className="text-[11.5px] text-slate-400 sm:hidden">
          {shown.map((e, i) => (
            <li key={`${e.time}-${i}`} className={cn("py-1.5", i > 0 && "border-t border-white/[0.06]")}>
              <p className="flex justify-between gap-3">
                <span className={e.event === "lost" ? "text-amber-300" : "text-slate-300"}>{eventName(e.event)}</span>
                <span className="shrink-0 text-slate-500">{when(e)}</span>
              </p>
              <p>{[e.reason, e.ssd_temp_c != null && `${e.ssd_temp_c} °C`, gap(e) && `car without a drive ${gap(e)}`].filter(Boolean).join(" · ")}</p>
            </li>
          ))}
        </ul>
        <table className="hidden w-full text-left text-[11.5px] text-slate-400 sm:table">
          <thead className="text-slate-500">
            <tr>{["When", "What", "Why", "Drive", "Car without a drive"].map((h) => <th key={h} className="whitespace-nowrap py-1 pr-3 font-medium">{h}</th>)}</tr>
          </thead>
          <tbody>
            {shown.map((e, i) => (
              <tr key={`${e.time}-${i}`} className="border-t border-white/[0.06]">
                <td className="whitespace-nowrap py-1 pr-3">{when(e)}</td>
                <td className={cn("whitespace-nowrap py-1 pr-3", e.event === "lost" && "text-amber-300")}>{eventName(e.event)}</td>
                <td className="py-1 pr-3">{e.reason ?? ""}</td>
                <td className="whitespace-nowrap py-1 pr-3">{e.ssd_temp_c != null ? `${e.ssd_temp_c} °C` : ""}</td>
                <td className="whitespace-nowrap py-1">{gap(e)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      </div>
    }>
      {events.length > 5 && <RowButton onClick={() => setAll((v) => !v)}>{all ? "Show less" : `Show all ${events.length}`}</RowButton>}
    </SettingRow>
  )
}

const inputClass = "mt-1 block w-full rounded-lg border border-white/10 bg-black/30 px-3 py-2 text-sm text-slate-100"

/** Choose a USB drive, see what is on it, confirm, and erase it for the car. */
export function PrepareDialog({ onClose }: { onClose: () => void }) {
  const { drives, reload } = useDrives({ query: "?disks=1" })
  const [id, setId] = useState("")
  const [size, setSize] = useState<string | null>(null)
  const [word, setWord] = useState("")
  const [error, setError] = useState<string | null>(null)
  const [sending, setSending] = useState(false)
  const disks = drives?.disks ?? []
  const disk = disks.find((d) => d.id === id) ?? (disks.length === 1 ? disks[0] : undefined)
  const gb = size ?? String(disk?.suggested_gb ?? "")
  const problem = disk && !disk.refusal ? camSizeProblem(gb, disk) : null
  const ready = !!disk && !disk.refusal && !problem && word === "ERASE"
  const start = async () => {
    if (!disk || !ready) return
    setSending(true)
    setError(null)
    try {
      await usbAction("prepare", { id: disk.id, serial: disk.serial, size_bytes: disk.size_bytes, cam_size: `${gb}G`, confirm: word })
      onClose()
    } catch (failure) {
      setError(failure instanceof Error ? failure.message : "Could not reach the Pi.")
      setSending(false)
    }
  }
  return (
    <Modal title="Set up a removable USB drive" onClose={onClose} dismissable={!sending} footer={
      <div className="flex justify-end gap-2">
        <RowButton disabled={sending} onClick={onClose}>Cancel</RowButton>
        <RowButton kind="destructive" disabled={!ready || sending} onClick={() => void start()}>{sending ? "Checking…" : "Erase and use this drive"}</RowButton>
      </div>
    }>
      <div className="space-y-4 text-sm text-slate-300">
        <p>
          The car gets a drive on this USB drive. Settings, keys, history and the SD card&apos;s own car drive stay on the SD card
          and are not touched.
        </p>
        {!drives ? <p role="status">Looking for USB drives…</p> : disks.length === 0 ? (
          <p>{drives.disks_error ?? "No USB drive found. Plug it into a blue USB 3 port, then look again."}</p>
        ) : (
          <SelectMenu label="USB drive" fullWidth value={disk?.id ?? ""} onChange={(next) => { setId(next); setSize(null); setWord("") }}
            options={[
              ...(disk ? [] : [{ value: "", label: "Choose a drive" }]),
              ...disks.map((d) => ({ value: d.id, label: `${d.model || d.path}, ${formatBytes(d.size_bytes)}` })),
            ]} />
        )}
        <RowButton disabled={sending} onClick={() => void reload()}>Look again</RowButton>
        {disk && <DiskContents disk={disk} />}
        {disk?.refusal && <Callout tone="red">{disk.refusal}</Callout>}
        {disk && !disk.refusal && (
          <>
            <label className="block text-xs text-slate-400">
              Size of the car&apos;s drive (GB). 1100 or more lets the car keep 24 hours. The rest holds snapshots.
              <input className={inputClass} inputMode="numeric" aria-label="Car drive size in GB" value={gb} disabled={sending}
                onChange={(event) => setSize(event.target.value.replace(/[^0-9]/g, ""))} />
            </label>
            {problem && <RowError>{problem}</RowError>}
            <Callout tone="red" title="Everything on this USB drive will be erased.">
              <label className="block">
                Type ERASE to confirm
                <input className={inputClass} aria-label="Type ERASE to confirm" autoComplete="off" autoCapitalize="characters" autoCorrect="off" spellCheck={false}
                  value={word} disabled={sending} onChange={(event) => setWord(event.target.value.toUpperCase())} />
              </label>
              {word !== "" && word !== "ERASE" && <p role="status" className="mt-1">Type the whole word ERASE.</p>}
            </Callout>
          </>
        )}
        {error && <RowError>{error}</RowError>}
      </div>
    </Modal>
  )
}

function DiskContents({ disk }: { disk: UsbDisk }) {
  return (
    <div className="rounded-lg border border-white/10 px-3 py-2 text-xs text-slate-400">
      <p>{[disk.path, disk.serial && `serial ${disk.serial}`].filter(Boolean).join(" · ")}</p>
      {disk.is_car_drive && <p className="mt-1 text-amber-300">This drive already is a Sentry USB car drive. Its footage would be erased.</p>}
      <p className="mt-1">{disk.parts.length ? "On it now:" : "It has no partitions."}</p>
      <ul>
        {disk.parts.map((p) => (
          <li key={p.path}>{[p.path, p.label || "no name", p.fstype || "unknown format", formatBytes(p.size_bytes)].join(" · ")}</li>
        ))}
      </ul>
    </div>
  )
}
