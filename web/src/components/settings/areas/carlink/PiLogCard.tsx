import { useEffect, useLayoutEffect, useRef, useState } from "react"
import { RowButton, RowError, SettingRow, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { carlink, parseLogPage, parseLogVerify, piTime, type LogEntryView, type LogVerify } from "./api"
import { droppedRelock, fields, summary } from "./logText"

const PAGE = 50
/** Entries shown before the list scrolls. */
export const VISIBLE = 5

/** The line of one entry: in plain words, or its fields for a kind without words. */
function Entry({ entry }: { entry: LogEntryView }) {
  const words = summary(entry.line)
  const rest = words ? "" : fields(entry.line)
  return (
    <>
      <span className="text-slate-500">{piTime(entry.at_ms)}</span>{" · "}
      {words ? <span className={words.failed ? "text-red-300" : "text-slate-200"}>{words.text}</span>
        : <b className="font-semibold text-slate-200">{entry.kind}</b>}
      {rest && <span className="text-slate-400"> · {rest}</span>}
      <span className="font-mono text-slate-600"> #{entry.n}</span>
    </>
  )
}

/** The Pi's append-only command log (D.8), newest first, and its chain check. */
export function PiLogCard({ headN }: { headN: number }) {
  const [entries, setEntries] = useState<LogEntryView[]>([])
  const [more, setMore] = useState(false)
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [verify, setVerify] = useState<LogVerify | null>(null)
  const list = useRef<HTMLUListElement>(null)
  const [maxHeight, setMaxHeight] = useState<number | undefined>(undefined)
  // Bumped when the list goes back to the newest page, so an older page asked
  // for before that is dropped instead of appended after a gap.
  const generation = useRef(0)

  // The list is as tall as its first VISIBLE entries; the rest scroll.
  useLayoutEffect(() => {
    const ul = list.current
    if (!ul) return
    const items = ul.querySelectorAll<HTMLLIElement>(":scope > li")
    if (items.length <= VISIBLE) { setMaxHeight(undefined); return }
    const last = items[VISIBLE - 1]
    setMaxHeight(last.offsetTop + last.offsetHeight + 1)
  }, [entries])

  // The newest page again whenever the log grows.
  useEffect(() => {
    let current = true
    generation.current++
    carlink("GET", `/log?limit=${PAGE}`, parseLogPage)
      .then((page) => {
        if (!current) return
        setEntries(page.entries)
        setMore(page.more)
        setError(null)
      })
      .catch((err: unknown) => { if (current) setError(err instanceof Error ? err.message : String(err)) })
    return () => { current = false }
  }, [headN])

  async function older() {
    const last = entries.at(-1)
    if (!last) return
    const asked = generation.current
    setLoading(true)
    try {
      const page = await carlink("GET", `/log?before=${last.n}&limit=${PAGE}`, parseLogPage)
      if (asked !== generation.current) return
      setEntries((shown) => [...shown, ...page.entries.filter((entry) => entry.n < last.n)])
      setMore(page.more)
    } catch (err) {
      if (asked === generation.current) setError(err instanceof Error ? err.message : String(err))
    } finally {
      setLoading(false)
    }
  }

  async function check() {
    setVerify(null)
    try {
      setVerify(await carlink("GET", "/log/verify", parseLogVerify))
    } catch (err) {
      setError(err instanceof Error ? err.message : String(err))
    }
  }

  return (
    <SettingsGroup title="Pi log">
      <SettingRow id="carlink-log" label="Every command and change, kept on this Pi"
        hint="Unpairing keeps it. Sentry Mate gets a copy of each entry."
        below={<div className="space-y-2">
          {verify && (verify.ok
            ? <p className="text-xs text-accent">Chain intact ({verify.entries} entries)</p>
            : <RowError>Chain broken: {verify.error ?? "unknown error"}</RowError>)}
          {error && <RowError>{error}</RowError>}
          {entries.length === 0 && !error && <p className="t-xs">Nothing logged yet.</p>}
          {entries.length > 0 && (
            <ul ref={list} aria-label="Pi log" style={{ maxHeight }}
              onScroll={(e) => {
                // Nearing the end loads the next older page.
                const el = e.currentTarget
                if (more && !loading && el.scrollHeight - el.scrollTop - el.clientHeight < 40) void older()
              }}
              className="relative divide-y divide-white/[0.06] overflow-y-auto overscroll-contain rounded-[10px] border border-white/[0.06]">
              {entries.map((entry) => (
                <li key={entry.n} className="px-3 py-1.5">
                  <details>
                    <summary className="cursor-pointer text-xs text-slate-300"><Entry entry={entry} /></summary>
                    <code className="mt-1 block break-all font-mono text-[11px] text-slate-400">{entry.line}</code>
                  </details>
                  {droppedRelock(entry.line) && <RowError>{droppedRelock(entry.line)}</RowError>}
                </li>
              ))}
            </ul>
          )}
          <div className="flex flex-wrap gap-2">
            {more && <RowButton disabled={loading} onClick={() => { void older() }}>{loading ? "Loading..." : "Older"}</RowButton>}
            <RowButton onClick={() => { void check() }}>Check the chain</RowButton>
          </div>
        </div>} />
    </SettingsGroup>
  )
}
