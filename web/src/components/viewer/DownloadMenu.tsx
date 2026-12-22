import { useEffect, useRef, useState } from "react"
import { DownloadIcon } from "@/components/icons"
import { DROPDOWN_OPTION, DROPDOWN_SURFACE } from "@/components/ui/dropdownStyles"
import { cn } from "@/lib/utils"

export interface DownloadChoice {
  label: string
  detail?: string
  run: () => void
}

/** The download button: what to save, from one camera's minute to the whole event. */
export default function DownloadMenu({ choices, className }: { choices: DownloadChoice[]; className?: string }) {
  const [open, setOpen] = useState(false)
  const root = useRef<HTMLDivElement>(null)
  const trigger = useRef<HTMLButtonElement>(null)
  const menu = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!open) return
    menu.current?.querySelector<HTMLElement>("button")?.focus()
    const outside = (event: PointerEvent) => {
      if (!root.current?.contains(event.target as Node)) setOpen(false)
    }
    document.addEventListener("pointerdown", outside)
    return () => document.removeEventListener("pointerdown", outside)
  }, [open])

  return (
    <div ref={root} className="relative">
      <button ref={trigger} type="button" className={className} title="Download" aria-label="Download" aria-haspopup="menu" aria-expanded={open} onClick={() => setOpen(!open)}>
        <DownloadIcon className="h-4 w-4" />
      </button>
      {open && (
        <div
          ref={menu}
          role="menu"
          aria-label="Download"
          className={cn(DROPDOWN_SURFACE, "absolute bottom-full right-0 z-50 mb-2 w-64 max-w-[calc(100vw-2rem)] p-1.5")}
          onKeyDown={(event) => {
            // The player's own shortcuts must not act while choosing here.
            event.stopPropagation()
            if (event.key === "Escape" || event.key === "Tab") { event.preventDefault(); setOpen(false); trigger.current?.focus() }
            if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return
            event.preventDefault()
            const items = [...(menu.current?.querySelectorAll<HTMLElement>("button") ?? [])]
            const at = items.indexOf(document.activeElement as HTMLElement)
            items[(at + (event.key === "ArrowDown" ? 1 : -1) + items.length) % items.length]?.focus()
          }}
        >
          {choices.map((choice) => (
            <button key={choice.label} type="button" role="menuitem" className={cn(DROPDOWN_OPTION, "w-full")}
              onClick={() => { setOpen(false); choice.run() }}>
              <span className="min-w-0 text-left">
                <span className="block">{choice.label}</span>
                {choice.detail && <span className="block text-[11px] text-slate-500">{choice.detail}</span>}
              </span>
            </button>
          ))}
        </div>
      )}
    </div>
  )
}
