import { useCallback, useRef, useState } from "react"
import type { View } from "./api"

/**
 * Sends one change. `shown` is how the page looks while the change waits for
 * the Pi's answer; without it the page waits. `master` is set by a change of
 * the master switch. Rejects when the Pi refuses.
 */
export type Change = (send: () => Promise<View>, shown?: (view: View) => View, master?: boolean) => Promise<void>

interface Waiting { shown: (view: View) => View; master?: boolean; sent: boolean; dropped: boolean }

/**
 * The changes of all the area's cards, sent one after the other in the order
 * they were made, so the Pi ends with the last one. Each answer is the whole
 * state, so `waiting` puts the changes still on their way over it: an earlier
 * answer never takes a later choice back. A refused change is taken off again
 * and the next one is still sent.
 *
 * Master off does not wait: it is sent at once, and again in its turn, because
 * an earlier change may reach the Pi after it. A master on that was not sent
 * yet is then never sent.
 */
export function useChanges(show: (view: View) => void) {
  const [waiting, setWaiting] = useState<Waiting[]>([])
  const queue = useRef<Waiting[]>([])
  const last = useRef<Promise<void>>(Promise.resolve())
  const answered = useRef(0)

  const change = useCallback<Change>((send, shown = (view) => view, master) => {
    const item: Waiting = { shown, master, sent: false, dropped: false }
    let early: Promise<unknown> | undefined
    if (master === false && queue.current.length > 0) {
      for (const other of queue.current) if (other.master && !other.sent) other.dropped = true
      // Its answer is not used: the one in its turn is the newer.
      early = send().catch(() => {})
    }
    queue.current = [...queue.current, item]
    setWaiting(queue.current)
    const before = last.current
    const run = (async () => {
      await before
      await early
      try {
        if (!item.dropped) {
          item.sent = true
          show(await send())
        }
      } finally {
        answered.current += 1
        queue.current = queue.current.filter((other) => other !== item)
        setWaiting(queue.current)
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
