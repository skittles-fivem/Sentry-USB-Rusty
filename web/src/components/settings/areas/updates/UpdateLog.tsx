import { useEffect, useRef, useState } from "react"

const MAX_LINES = 400

/** "21:27:22 message", without the start of the Pi and the stage the log also records. */
function shortLogLine(line: string): string {
  return line.replace(/^\d{4}-\d{2}-\d{2}T(\d{2}:\d{2}:\d{2})\S*\s+up=\S+\s+boot=\S+\s+(?:\[[^\]]+\]\s*)?/, "$1 ")
}

/**
 * The update log as it is written, from when this opened. The newest line
 * shows while it is closed. Asked for only while `polling`: the Pi can't
 * answer during its restart.
 */
export function UpdateLog({ polling }: { polling: boolean }) {
  const [open, setOpen] = useState(false)
  const [lines, setLines] = useState<string[]>([])
  const cursor = useRef<string | null>(null)
  const box = useRef<HTMLPreElement>(null)
  const pinned = useRef(true)

  useEffect(() => {
    if (!polling) return
    const abort = new AbortController()
    let timer: ReturnType<typeof setTimeout> | undefined
    async function load() {
      try {
        const query = cursor.current ? `?cursor=${encodeURIComponent(cursor.current)}` : ""
        const response = await fetch(`/api/logs/update/tail${query}`, { signal: abort.signal, cache: "no-store" })
        const data = response.ok ? await response.json() as { content?: unknown; cursor?: unknown } : null
        if (typeof data?.content === "string" && typeof data.cursor === "string") {
          // The first answer is what older updates wrote.
          const first = cursor.current === null
          cursor.current = data.cursor
          const fresh = first ? [] : data.content.split("\n").filter((line) => line.trim()).map(shortLogLine)
          if (fresh.length && !abort.signal.aborted) setLines((now) => [...now, ...fresh].slice(-MAX_LINES))
        }
      } catch { /* the next one tries again */ }
      if (!abort.signal.aborted) timer = setTimeout(load, 2000)
    }
    void load()
    return () => { abort.abort(); if (timer) clearTimeout(timer) }
  }, [polling])

  useEffect(() => {
    const el = box.current
    if (el && pinned.current) el.scrollTop = el.scrollHeight
  }, [lines, open])

  if (!lines.length) return null
  return (
    <details className="w-full text-left text-xs text-slate-500" open={open} onToggle={(e) => setOpen(e.currentTarget.open)}>
      <summary className="cursor-pointer select-none hover:text-slate-300">
        Live output{!open && <span className="t-mono mt-1 block break-words text-[11px] text-slate-400">{lines[lines.length - 1]}</span>}
      </summary>
      <pre ref={box} data-testid="update-live-output"
        onScroll={(e) => { const el = e.currentTarget; pinned.current = el.scrollHeight - el.scrollTop - el.clientHeight < 24 }}
        className="t-mono mt-2 max-h-[35vh] overflow-auto whitespace-pre-wrap break-words rounded-lg border border-white/[0.06] bg-black/30 px-3 py-2 text-[11px] leading-relaxed text-slate-300">
        {lines.join("\n")}
      </pre>
    </details>
  )
}
