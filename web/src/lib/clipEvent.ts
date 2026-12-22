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
