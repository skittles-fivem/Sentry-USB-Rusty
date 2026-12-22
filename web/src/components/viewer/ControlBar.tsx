import { useEffect, useRef, useState } from "react"
import { SelectMenu } from "@/components/ui/SelectMenu"
import {
  BoltIcon,
  ExpandMoreIcon,
  FullscreenExitIcon,
  FullscreenIcon,
  PauseIcon,
  PlayArrowIcon,
  ScheduleIcon,
  SkipNextIcon,
  SkipPreviousIcon,
  VideocamIcon,
} from "@/components/icons"
import { DROPDOWN_SURFACE } from "@/components/ui/dropdownStyles"
import type { ClipPlayer } from "@/hooks/useClipPlayer"
import { clockPosition } from "@/lib/clipEvent"
import { clipMomentIso, clipMomentMs, formatClipClock, formatClipDay, formatClipMinute, formatElapsed } from "@/lib/clipTime"
import { useClockValue, type PlaybackClock } from "@/lib/playbackClock"
import { createSeekQueue } from "@/lib/seekQueue"
import { cn } from "@/lib/utils"
import DownloadMenu, { type DownloadChoice } from "./DownloadMenu"

const SPEEDS = [0.5, 1, 1.5, 2, 4]
// A day of Recent clips is hundreds of minutes; that many ticks is just noise.
const MAX_SEGMENT_TICKS = 40
// Clips longer than this can be sent to a clock time; on a phone, one pixel of
// a day's timeline is more than a minute.
const JUMP_FROM_SECONDS = 15 * 60

// While the timeline is dragged, how often to check whether the cameras have
// caught up with the last place they were sent.
const SCRUB_CHECK_MS = 50
// A load that has not finished by now no longer holds up the next one.
const SCRUB_PATIENCE_MS = 1500

const iconButton = "rounded-lg p-1.5 text-slate-400 transition-colors hover:bg-white/10 hover:text-slate-100"

// Elapsed and total time. Only this redraws as the seconds pass. While the
// timeline is dragged it shows the place under the pointer instead.
function Elapsed({ clock, before, total, scrub }: { clock: PlaybackClock; before: number; total: number; scrub: number | null }) {
  const seconds = useClockValue(clock, Math.floor)
  return (
    <span className="shrink-0 whitespace-nowrap text-xs tabular-nums text-slate-400">
      {formatElapsed(scrub ?? before + seconds)} / {formatElapsed(total)}
    </span>
  )
}

// Date and time of the moment on screen, by the car's clock: the current
// minute's own file name plus the time into it.
interface ClipClockProps {
  clock: PlaybackClock
  stamp: string
  /** While the timeline is dragged: the minute under the pointer, and how far into it. */
  scrub: { stamp: string; offset: number } | null
  className?: string
}

function ClipClock({ clock, stamp, scrub, className }: ClipClockProps) {
  const second = useClockValue(clock, (t) => Math.floor(t + 0.001))
  const moment = scrub ? clipMomentMs(scrub.stamp, Math.floor(scrub.offset + 0.001)) : clipMomentMs(stamp, second)
  if (moment === null) return null
  return (
    <time
      dateTime={clipMomentIso(moment)}
      title="When this moment was recorded, by the car's clock"
      className={cn("flex items-center gap-1.5 whitespace-nowrap text-xs", className)}
    >
      <ScheduleIcon className="h-3.5 w-3.5 shrink-0 text-slate-500" aria-hidden="true" />
      <span className="sr-only">Clip time: </span>
      <span className="text-slate-400">{formatClipDay(moment)}</span>
      <span className="font-medium tabular-nums text-slate-100">{formatClipClock(moment)}</span>
    </time>
  )
}

interface JumpClockProps extends ClipClockProps {
  /** Start time of every minute, and how long each is. */
  stamps: string[]
  durations: number[]
  onSeek: (seconds: number) => void
}

// The clip time as a button: type a clock time and the player goes there.
function JumpClock({ stamps, durations, onSeek, className, ...clip }: JumpClockProps) {
  const [open, setOpen] = useState(false)
  const [time, setTime] = useState("")
  const [note, setNote] = useState<string | null>(null)
  const root = useRef<HTMLDivElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  useEffect(() => {
    if (!open) return
    const outside = (event: PointerEvent) => {
      if (!root.current?.contains(event.target as Node)) setOpen(false)
    }
    document.addEventListener("pointerdown", outside)
    return () => document.removeEventListener("pointerdown", outside)
  }, [open])

  const first = clipMomentMs(stamps[0] ?? "", 0)
  const last = clipMomentMs(stamps[stamps.length - 1] ?? "", 0)
  const minuteOf = (ms: number | null) => (ms === null ? undefined : clipMomentIso(ms).slice(11, 16))
  // Past midnight the end is earlier in the day than the start; no limits then.
  const sameDay = first !== null && last !== null && clipMomentIso(first).slice(0, 10) === clipMomentIso(last).slice(0, 10)

  const show = () => {
    setTime(minuteOf(clipMomentMs(clip.stamp, clip.clock.get())) ?? "")
    setNote(null)
    setOpen(true)
  }
  const go = () => {
    const place = clockPosition(time, stamps, durations)
    if (!place) { setNote("Enter a time first."); return }
    onSeek(place.global)
    if (place.exact) { setOpen(false); trigger.current?.focus() }
    else setNote(`Nothing was recorded then. This is the nearest, ${formatClipMinute(place.ms)}.`)
  }

  return (
    <div ref={root} className={cn("relative w-fit", className)}>
      <button
        ref={trigger}
        type="button"
        onClick={() => (open ? setOpen(false) : show())}
        aria-expanded={open}
        aria-haspopup="dialog"
        title="Go to a clock time"
        className="flex items-center gap-1 rounded-lg px-1.5 py-1 transition-colors hover:bg-white/10"
      >
        <ClipClock {...clip} />
        <ExpandMoreIcon className="h-3.5 w-3.5 text-slate-500" aria-hidden="true" />
      </button>
      {open && (
        <form
          role="dialog"
          aria-label="Go to a clock time"
          className={cn(DROPDOWN_SURFACE, "absolute bottom-full left-0 z-50 mb-2 w-64 max-w-[calc(100vw-2rem)] p-3")}
          onSubmit={(event) => { event.preventDefault(); go() }}
          onKeyDown={(event) => {
            event.stopPropagation()
            if (event.key === "Escape") { event.preventDefault(); setOpen(false); trigger.current?.focus() }
          }}
          noValidate
        >
          <label className="block text-xs text-slate-400">
            Go to
            <div className="mt-1.5 flex gap-2">
              <input
                type="time"
                autoFocus
                value={time}
                min={sameDay ? minuteOf(first) : undefined}
                max={sameDay ? minuteOf(last) : undefined}
                onChange={(event) => { setTime(event.target.value); setNote(null) }}
                className="min-w-0 flex-1 rounded-lg border border-white/10 bg-white/5 px-2.5 py-2 text-base text-slate-100 outline-none [color-scheme:dark] focus-visible:border-blue-400 sm:text-sm"
              />
              <button type="submit" className="rounded-lg bg-blue-500 px-4 text-sm font-medium text-white transition-colors hover:bg-blue-600">Go</button>
            </div>
          </label>
          {first !== null && last !== null && (
            <p className="mt-2 text-[11px] text-slate-500">Recorded between {formatClipMinute(first)} and {formatClipMinute(last)}</p>
          )}
          {note && <p role="status" className="mt-1.5 text-[11px] text-amber-300">{note}</p>}
        </form>
      )}
    </div>
  )
}

interface SeekBarProps {
  clock: PlaybackClock
  before: number
  total: number
  durations: number[]
  eventGlobal: number | null
  eventTitle: string
  onSeek: (seconds: number) => void
  /** True while the cameras are still getting to where they were last sent. */
  isBusy: () => boolean
  /** The place under the pointer while the timeline is dragged, else null. */
  scrub: number | null
  onScrub: (seconds: number | null) => void
  className?: string
}

// The timeline. Works with mouse, pen and touch; the arrow keys skip.
//
// The thumb follows the pointer at once, but the cameras are only sent to
// one place at a time (see seekQueue).
function SeekBar({ clock, before, total, durations, eventGlobal, eventTitle, onSeek, isBusy, scrub, onScrub, className }: SeekBarProps) {
  const quarter = useClockValue(clock, (t) => Math.round(t * 4))
  const dragging = useRef(false)
  const [queue] = useState(() => createSeekQueue(SCRUB_PATIENCE_MS))
  const timer = useRef<ReturnType<typeof setInterval> | null>(null)
  const position = Math.min(scrub ?? before + quarter / 4, total)
  const percent = total > 0 ? (position / total) * 100 : 0

  const stop = () => {
    if (timer.current !== null) clearInterval(timer.current)
    timer.current = null
  }
  useEffect(() => stop, [])

  // Send the cameras to the wanted place, if they are free to go.
  const pump = (force = false) => {
    queue.pump(performance.now(), isBusy(), onSeek, force)
    if (!dragging.current && queue.idle) {
      stop()
      onScrub(null)
    }
  }

  const want = (e: React.PointerEvent<HTMLDivElement>) => {
    const box = e.currentTarget.getBoundingClientRect()
    if (box.width <= 0 || total <= 0) return
    const target = Math.max(0, Math.min(1, (e.clientX - box.left) / box.width)) * total
    queue.want(target)
    onScrub(target)
  }

  const ticks: number[] = []
  if (durations.length > 1 && durations.length <= MAX_SEGMENT_TICKS && total > 0) {
    let sum = 0
    for (let i = 0; i < durations.length - 1; i++) {
      sum += durations[i]
      ticks.push((sum / total) * 100)
    }
  }

  return (
    <div
      role="slider"
      tabIndex={0}
      aria-label="Position in the clip"
      aria-valuemin={0}
      aria-valuemax={Math.round(total)}
      aria-valuenow={Math.round(position)}
      aria-valuetext={`${formatElapsed(position)} of ${formatElapsed(total)}`}
      className={cn("group flex h-6 cursor-pointer touch-none items-center outline-none", className)}
      onPointerDown={(e) => {
        if (e.pointerType === "mouse" && e.button !== 0) return
        dragging.current = true
        try { e.currentTarget.setPointerCapture(e.pointerId) } catch { /* not captured */ }
        want(e)
        // A click goes straight there; a drag carries on from it.
        pump(true)
        if (timer.current === null) timer.current = setInterval(pump, SCRUB_CHECK_MS)
      }}
      onPointerMove={(e) => { if (dragging.current) want(e) }}
      onPointerUp={() => { dragging.current = false; pump() }}
      onPointerCancel={() => { dragging.current = false; pump() }}
    >
      <div className="relative h-1 w-full rounded-full bg-white/15 transition-[height] group-hover:h-1.5 group-focus-visible:ring-2 group-focus-visible:ring-blue-400">
        <div className="h-full rounded-full bg-blue-500" style={{ width: `${percent}%` }} />
        {ticks.map((tick, i) => (
          <div key={i} className="absolute top-0 h-full w-px bg-black/50" style={{ left: `${tick}%` }} />
        ))}
        {/* The moment the event happened */}
        {eventGlobal !== null && total > 0 && (
          <div
            className="absolute -top-1 h-[calc(100%+8px)] w-0.5 -translate-x-1/2 rounded-full bg-amber-400"
            style={{ left: `${Math.min(100, (eventGlobal / total) * 100)}%` }}
            title={eventTitle}
          />
        )}
        <div
          className="absolute top-1/2 h-3 w-3 -translate-x-1/2 -translate-y-1/2 rounded-full bg-white shadow"
          style={{ left: `${percent}%` }}
        />
      </div>
    </div>
  )
}

interface ControlBarProps {
  player: ClipPlayer
  /** Start time of the minute on screen, from its file name. */
  stamp: string
  /** Start time of every minute of the clip, in order. */
  stamps: string[]
  /** How many cameras this clip has. */
  cameraCount: number
  eventGlobal: number | null
  eventTitle: string
  onJumpToEvent: () => void
  downloads: DownloadChoice[]
  fullscreen: boolean
  onFullscreen: () => void
}

// One slim row of controls, like Sentry Studio's. On a narrow player the
// timeline and the clip time take a line each above the buttons.
export default function ControlBar({
  player, stamp, stamps, cameraCount, eventGlobal, eventTitle, onJumpToEvent, downloads, fullscreen, onFullscreen,
}: ControlBarProps) {
  const { clock, before, total, durations, playing, speed } = player
  const allCameras = player.active.size >= cameraCount
  // The place under the pointer while the timeline is dragged.
  const [scrub, setScrub] = useState<number | null>(null)
  const scrubPlace = scrub === null ? null : player.locate(scrub)
  const scrubMoment = scrubPlace && stamps[scrubPlace.index] ? { stamp: stamps[scrubPlace.index], offset: scrubPlace.offset } : null
  const seekBar = (className: string) => (
    <SeekBar
      clock={clock}
      before={before}
      total={total}
      durations={durations}
      eventGlobal={eventGlobal}
      eventTitle={eventTitle}
      onSeek={player.seekToGlobal}
      isBusy={player.busy}
      scrub={scrub}
      onScrub={setScrub}
      className={className}
    />
  )

  const clipClock = (plain: string, button: string) => (total > JUMP_FROM_SECONDS
    ? <JumpClock clock={clock} stamp={stamp} scrub={scrubMoment} stamps={stamps} durations={durations} onSeek={player.seekToGlobal} className={button} />
    : <ClipClock clock={clock} stamp={stamp} scrub={scrubMoment} className={plain} />)

  return (
    <div className="glass-card @container relative z-20 shrink-0 px-2 py-1">
      {seekBar("@3xl:hidden")}
      {clipClock("mb-1 @3xl:hidden", "-ml-1.5 mb-0.5 @3xl:hidden")}

      <div className="flex items-center gap-1 @sm:gap-1.5">
        <button
          onClick={() => player.skip(-5)}
          className={iconButton}
          title="Back 5 seconds (←, or Shift+← for 15)"
          aria-label="Back 5 seconds"
        >
          <SkipPreviousIcon className="h-4 w-4" />
        </button>
        <button
          onClick={player.togglePlay}
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-blue-500/20 text-blue-400 transition-colors hover:bg-blue-500/30"
          title="Play or pause (Space)"
          aria-label={playing ? "Pause" : "Play"}
        >
          {playing ? <PauseIcon className="h-4 w-4" /> : <PlayArrowIcon className="h-4 w-4 translate-x-px" />}
        </button>
        <button
          onClick={() => player.skip(5)}
          className={iconButton}
          title="Forward 5 seconds (→, or Shift+→ for 15)"
          aria-label="Forward 5 seconds"
        >
          <SkipNextIcon className="h-4 w-4" />
        </button>

        <Elapsed clock={clock} before={before} total={total} scrub={scrub} />
        {clipClock("ml-1 hidden @3xl:flex", "hidden @3xl:block")}

        {seekBar("mx-2 hidden min-w-0 flex-1 @3xl:flex")}
        <div className="flex-1 @3xl:hidden" />

        {eventGlobal !== null && (
          <button
            onClick={onJumpToEvent}
            className="flex items-center gap-1 rounded-lg px-1.5 py-1 text-[11px] font-medium text-amber-400 transition-colors hover:bg-amber-500/15"
            title={`Jump to the event (E)${eventTitle ? ` — ${eventTitle}` : ""}`}
            aria-label="Jump to the event"
          >
            <BoltIcon className="h-4 w-4" aria-hidden="true" />
            <span className="hidden @xl:inline">Event</span>
          </button>
        )}

<SelectMenu
          label="Playback speed"
          size="row"
          align="end"
          value={String(speed)}
          onChange={(v) => player.setSpeed(Number(v))}
          options={SPEEDS.map((s) => ({ value: String(s), label: `${s}x` }))}
          className="border-white/10 bg-transparent px-1.5 text-[11px] font-medium text-slate-300"
        />

        {cameraCount > 1 && (
          <button
            onClick={() => player.setAllCameras(!allCameras)}
            aria-pressed={allCameras}
            // Left out on the narrowest phones, where tapping a camera does the same job.
            className={cn(iconButton, "hidden items-center gap-1 text-[11px] font-medium tabular-nums @sm:flex", allCameras && "text-blue-400")}
            title={allCameras ? "Playing every camera. Play only the front camera" : "Play every camera"}
            aria-label={allCameras ? "Play only the front camera" : "Play every camera"}
          >
            <VideocamIcon className="h-4 w-4" aria-hidden="true" />
            {player.active.size}
          </button>
        )}

        {downloads.length > 0 && <DownloadMenu choices={downloads} className={iconButton} />}

        <button onClick={onFullscreen} className={iconButton} title="Fullscreen (F)" aria-label={fullscreen ? "Leave fullscreen" : "Fullscreen"}>
          {fullscreen ? <FullscreenExitIcon className="h-4 w-4" /> : <FullscreenIcon className="h-4 w-4" />}
        </button>
      </div>
    </div>
  )
}
