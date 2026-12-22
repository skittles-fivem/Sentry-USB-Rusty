/** One line of the notes: a heading, a bullet or text. */
interface NoteLine { kind: "heading" | "bullet" | "text"; text: string; deep: boolean }

/** The release notes' Markdown as plain lines: marks go, words stay. */
function noteLines(notes: string): NoteLine[] {
  return notes.replace(/<!--[\s\S]*?-->/g, "").split(/\r?\n/).flatMap((raw): NoteLine[] => {
    const text = (value: string) => value.replace(/\[([^\]]+)\]\([^)]*\)/g, "$1").replace(/\*\*|__|`/g, "").trim()
    const heading = /^\s*#{1,6}\s+(.*)$/.exec(raw)
    if (heading) return [{ kind: "heading", text: text(heading[1]), deep: false }]
    const bullet = /^(\s*)[-*+]\s+(.*)$/.exec(raw)
    if (bullet) return [{ kind: "bullet", text: text(bullet[2]), deep: bullet[1].length >= 2 }]
    return text(raw) ? [{ kind: "text", text: text(raw), deep: false }] : []
  })
}

/** "What's new", closed until asked for. Nothing when the release has no notes. */
export function ReleaseNotes({ notes, href }: { notes: string; href?: string }) {
  const lines = noteLines(notes ?? "")
  if (!lines.length) return null
  return (
    <details className="text-xs text-slate-400">
      <summary className="cursor-pointer select-none py-1 text-blue-400 hover:text-blue-300">What’s new</summary>
      <div className="mt-1 max-h-[40vh] space-y-1 overflow-y-auto rounded-lg border border-white/[0.06] bg-black/20 px-3 py-2 leading-relaxed text-slate-300">
        {lines.map((line, i) => line.kind === "heading"
          ? <p key={i} className="pt-1 font-semibold text-slate-100">{line.text}</p>
          : line.kind === "bullet"
            ? <p key={i} className={line.deep ? "relative pl-7" : "relative pl-3.5"}><span aria-hidden="true" className="absolute -ml-3">•</span>{line.text}</p>
            : <p key={i}>{line.text}</p>)}
        {href && (
          <p className="pt-1">
            <a href={href} target="_blank" rel="noopener noreferrer" className="text-blue-400 hover:text-blue-300">Open on GitHub</a>
          </p>
        )}
      </div>
    </details>
  )
}
