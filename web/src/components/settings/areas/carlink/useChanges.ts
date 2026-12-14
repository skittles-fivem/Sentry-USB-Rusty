import { useCallback, useRef, useState } from "react"
import type { View } from "./api"

/**
 * Sends one change. `shown` is how the page looks while the change waits for
 * the Pi's answer; without it the page waits. Rejects when the Pi refuses.
 */
export type Change = (send: () => Promise<View>, shown?: (view: View) => View) => Promise<void>

interface Waiting { shown: (view: View) => View }

/**
 * The changes of all the area's cards, sent one after the other in the order
 * they were made, so the Pi ends with the last one. Each answer is the whole
 * state, so `waiting` puts the changes still on their way over it: an earlier
 * answer never takes a later choice back. A refused change is taken off again
 * and the next one is still sent.
 */
export function useChanges(show: (view: View) => void) {
  const [waiting, setWaiting] = useState<Waiting[]>([])
  const last = useRef<Promise<void>>(Promise.resolve())
  const answered = useRef(0)

  const change = useCallback<Change>((send, shown = (view) => view) => {
    const item: Waiting = { shown }
    setWaiting((items) => [...items, item])
    const before = last.current
    const run = (async () => {
      await before
      try {
        show(await send())
      } finally {
        answered.current += 1
        setWaiting((items) => items.filter((other) => other !== item))
      }
    })()
    last.current = run.catch(() => {})
    return run
  }, [show])

  /** Starts a read; the answer is old once a change was answered after it started. */
  const startRead = useCallback(() => {
    const start = answered.current
    return () => start !== answered.current
  }, [])

  const withWaiting = (view: View) => waiting.reduce((next, item) => item.shown(next), view)
  return { change, startRead, withWaiting }
}
