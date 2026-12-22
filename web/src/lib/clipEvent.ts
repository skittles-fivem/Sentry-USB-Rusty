// What a Sentry or Saved clip's event.json says about the event.

import { parseClipStamp } from "@/lib/clipTime"

/**
 * The camera that triggered an event. Tesla writes it as a number; several
 * numbers are front-facing cameras that are saved as the one "front" file.
 * (The table Sentry Studio uses.)
 */
const EVENT_CAMERAS: Record<string, string> = {
  "0": "front",
  "1": "front",
  "2": "front",
  "3": "left_pillar",
  "4": "right_pillar",
  "5": "left_repeater",
  "6": "right_repeater",
  "7": "back",
}

/** Camera name for event.json's `camera`, or null when it names none we know. */
export function eventCamera(index: string | number | undefined | null): string | null {
  if (index === undefined || index === null) return null
  return EVENT_CAMERAS[String(index).trim()] ?? null
}

export interface EventPosition {
  /** Index of the segment the event happened in. */
  segment: number
  /** Seconds into that segment. */
  offset: number
  /** Seconds from the start of the whole clip. */
  global: number
}

export interface StartPosition {
  segment: number
  offset: number
}

/** `seconds` before an event, for a clip to start at; the clip's start when the event is nearer to it. */
export function startBefore(event: StartPosition, seconds: number, segmentSeconds: number[]): StartPosition {
  let { segment, offset } = event
  offset -= seconds
  while (offset < 0 && segment > 0) {
    segment -= 1
    offset += segmentSeconds[segment] ?? 0
  }
  return { segment, offset: Math.max(0, offset) }
}

/**
 * Where a clock time is in a clip, for opening a drive's footage. A time in a
 * short gap goes to the next minute; null when the footage around it is gone.
 */
export function momentPosition(ms: number, segmentStamps: string[], segmentSeconds: number[]): StartPosition | null {
  const inside = eventPosition(ms, segmentStamps, segmentSeconds)
  if (inside) return { segment: inside.segment, offset: inside.offset }
  const next = segmentStamps.findIndex((stamp) => {
    const start = parseClipStamp(stamp)
    return start !== null && start >= ms && start - ms <= 120_000
  })
  return next >= 0 ? { segment: next, offset: 0 } : null
}

export interface ClockPosition {
  /** Seconds from the start of the whole clip. */
  global: number
  /** The clock time that is there. */
  ms: number
  /** False when nothing was recorded in the asked minute, and this is the nearest that was. */
  exact: boolean
}

/**
 * Where a clock time (`14:35`) is in a clip, or the nearest recorded moment.
 * A minute that was recorded only in part starts at the part there is.
 */
export function clockPosition(time: string, segmentStamps: string[], segmentSeconds: number[]): ClockPosition | null {
  const match = /^(\d{2}):(\d{2})/.exec(time)
  if (!match) return null
  const intoDay = (Number(match[1]) * 60 + Number(match[2])) * 60_000
  let best: ClockPosition | null = null
  let bestAway = Infinity
  let before = 0
  for (let i = 0; i < segmentStamps.length; i++) {
    const start = parseClipStamp(segmentStamps[i])
    const length = segmentSeconds[i] ?? 0
    if (start !== null) {
      const midnight = Math.floor(start / 86_400_000) * 86_400_000
      // A minute can run past midnight, so the next day's time counts too.
      for (const asked of [midnight + intoDay, midnight + 86_400_000 + intoDay]) {
        const end = start + length * 1000
        // The nearest minute is shown from its start, never its very end.
        const at = asked < start || asked >= end ? start : asked
        const away = asked < start ? Math.max(0, start - asked - 59_999) : Math.max(0, asked - end + 1)
        if (away < bestAway) {
          bestAway = away
          best = { global: before + (at - start) / 1000, ms: at, exact: away === 0 }
        }
      }
    }
    before += length
  }
  return best
}

// The event can be stamped a moment after the last file closes.
const END_SLACK_SECONDS = 5

/**
 * Where on the clip's timeline an event happened, or null when it falls
 * outside the footage (before it, in a gap, or well after it ends).
 *
 * Found from the event's own segment, not as time since the first file:
 * segments are not exactly a minute long, and the timeline skips any gaps.
 */
export function eventPosition(
  eventMs: number | null,
  segmentStamps: string[],
  segmentSeconds: number[],
): EventPosition | null {
  if (eventMs === null) return null
  let before = 0
  let found: EventPosition | null = null
  for (let i = 0; i < segmentStamps.length; i++) {
    const start = parseClipStamp(segmentStamps[i])
    const length = segmentSeconds[i] ?? 0
    if (start !== null && eventMs >= start) {
      const offset = (eventMs - start) / 1000
      if (offset <= length) found = { segment: i, offset, global: before + offset }
      else if (offset <= length + END_SLACK_SECONDS) found = { segment: i, offset: length, global: before + length }
      else found = null
    }
    before += length
  }
  return found
}
