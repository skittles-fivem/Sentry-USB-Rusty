import { useCallback, useEffect, useRef, useState } from "react"
import { NoAnswer, type View } from "./api"

/**
 * What a change of the Pi's own switches and limits does: `off` is the master
 * switch off, `on` turns the master switch or a group on. Any other change
 * (pairing, car codes) has no kind.
 */
export type SettingsKind = "off" | "on" | "settings"

/**
 * Sends one change. `send` gets the settings revision the page goes by.
 * `shown` is how the page looks while the change waits for the Pi's answer;
 * without it the page waits. Rejects when the Pi refuses.
 */
export type Change = (
  send: (rev: string | null) => Promise<View>, shown?: (view: View) => View, kind?: SettingsKind,
) => Promise<void>

interface Waiting { shown: (view: View) => View; kind?: SettingsKind; order: number; sent: boolean; dropped: boolean; drop: () => void }

/** The newest press of an "on" or "off" in this window; it counts presses, also those of an area that was left. */
let newestPress = 0
let presses = 0

/**
 * The changes of all the area's cards, sent one after the other in the order
 * they were made. Each answer is the whole state, so `withWaiting` puts the
 * changes still on their way over it: an earlier answer never takes a later
 * choice back.
 *
 * The Pi keeps a late "on" from undoing a newer "off": a settings change names
 * the revision of the state it was made on, and the Pi refuses an old one. So
 * that revision moves only with what the page showed at the press: a read while
 * nothing waits, or the answer to the settings change before.
 *
 * Master off does not wait: it is sent at once. An "on" from before it counts no
 * more, nor does one that was not sent when the area is left.
 *
 * `again` goes up when the state must be read again: after a change that
 * failed, and after an answer older than the one already shown.
 */
export function useChanges(show: (view: View) => void) {
  const [waiting, setWaiting] = useState<Waiting[]>([])
  const [again, setAgain] = useState(0)
  const queue = useRef<Waiting[]>([])
  const last = useRef<Promise<unknown>>(Promise.resolve())
  const rev = useRef<string | null>(null)
  const newest = useRef(0)
  const answered = useRef(0)
  const unsure = useRef(false)

  const dropOns = useCallback((sentToo: boolean) => {
    for (const item of queue.current) {
      if (item.kind === "on" && (sentToo || !item.sent)) item.drop()
    }
  }, [])
  useEffect(() => () => dropOns(false), [dropOns])

  const change = useCallback<Change>((send, shown = (view) => view, kind) => {
    const item: Waiting = { shown, kind, order: ++presses, sent: false, dropped: false, drop: () => {} }
    const dropped = new Promise<void>((resolve) => {
      item.drop = () => {
        item.dropped = true
        resolve()
      }
    })
    if (kind === "off") dropOns(true)
    if (kind === "off" || kind === "on") newestPress = item.order
    queue.current = [...queue.current, item]
    setWaiting(queue.current)
    const before = last.current
    const ask = async () => {
      const off = kind === "off"
      if (!off) await before
      if (item.dropped) return null
      item.sent = true
      try {
        return await send(rev.current)
      } catch (err) {
        // No answer to an "off": the Pi may not have it, and an earlier "on" may
        // still get there. Once more, in its turn, unless something newer was pressed.
        if (!off || !(err instanceof NoAnswer)) throw err
        await before
        if (newestPress !== item.order) throw err
        return await send(rev.current)
      }
    }
    const run = (async () => {
      let view: View | null = null
      try {
        view = await ask()
      } catch (err) {
        unsure.current = true
        throw err
      } finally {
        answered.current += 1
        queue.current = queue.current.filter((other) => other !== item)
        if (view && item.order > newest.current) {
          newest.current = item.order
          if (kind || queue.current.length === 0) rev.current = view.settings_rev
          show(view)
        } else if (view) unsure.current = true
        setWaiting(queue.current)
        if (unsure.current && queue.current.length === 0) {
          unsure.current = false
          setAgain((n) => n + 1)
        }
      }
    })()
    last.current = Promise.allSettled([before, run])
    return Promise.race([run, dropped])
  }, [show, dropOns])

  /** Starts a read. Its answer is not shown while a change waits, or once one was answered after it started. */
  const startRead = useCallback(() => {
    const start = answered.current
    return () => start !== answered.current || queue.current.length > 0
  }, [])

  /** Shows the state a read answered. */
  const showRead = useCallback((view: View) => {
    rev.current = view.settings_rev
    show(view)
  }, [show])

  const withWaiting = (view: View) => waiting.reduce((next, item) => item.dropped ? next : item.shown(next), view)
  return { change, startRead, showRead, withWaiting, again }
}
