import type { ReactNode } from "react"
import { cn } from "@/lib/utils"

interface TabBarProps<T extends string> {
  tabs: readonly T[]
  active: T
  onSelect: (next: T) => void
  /** Use the horizontal-scroll variant on narrow viewports (>= 4 tabs at <640px). */
  scrollable?: boolean
  /** Label for each tab id; defaults to the id itself. */
  renderLabel?: (tab: T) => ReactNode
  /** Accessible name of the tab list. */
  label?: string
  className?: string
}

export function TabBar<T extends string>({
  tabs,
  active,
  onSelect,
  scrollable = false,
  renderLabel,
  label,
  className,
}: TabBarProps<T>) {
  const inner = (
    <div className={cn("tab-bar", scrollable && "tab-bar--scroll", !scrollable && className)} role="tablist" aria-label={label}>
      {tabs.map((t) => (
        <button
          key={t}
          type="button"
          role="tab"
          aria-selected={active === t}
          className={cn("tab-item flex items-center justify-center gap-2", active === t && "active")}
          onClick={() => onSelect(t)}
        >
          {renderLabel ? renderLabel(t) : t}
        </button>
      ))}
    </div>
  )
  return scrollable ? <div className={cn("tab-bar-wrap", className)}>{inner}</div> : inner
}
