import type { ReactNode } from "react"
import { Link } from "react-router-dom"
import { ArrowBackIcon } from "@/components/icons"
import { cn } from "@/lib/utils"

export const PAGE_TITLE_CLASS = "text-2xl font-bold text-slate-100"
/** Secondary page action button (Files, Snapshots, Logs, dialogs). */
export const PAGE_ACTION_BUTTON =
  "inline-flex min-h-9 items-center justify-center gap-2 rounded-xl border border-white/10 bg-white/5 px-3 py-2 text-sm text-slate-300 hover:bg-white/10 disabled:opacity-50"

/** The "← Back to …" text link used above detail pages. */
export function BackLink({ to, children }: { to: string; children: ReactNode }) {
  return (
    <Link
      to={to}
      className="mb-3 inline-flex items-center gap-2 py-1 text-sm text-slate-400 hover:text-slate-200"
    >
      <ArrowBackIcon className="h-4 w-4" />
      {children}
    </Link>
  )
}

interface PageHeaderProps {
  title: ReactNode
  subtitle?: ReactNode
  /** Optional back link shown above the title: { to, label }. */
  back?: { to: string; label: string }
  /** Buttons or controls on the right; they wrap below the title on narrow screens. */
  actions?: ReactNode
  className?: string
}

/** Shared page title block: one title size, optional subtitle, back link and actions. */
export function PageHeader({ title, subtitle, back, actions, className }: PageHeaderProps) {
  return (
    <div className={className}>
      {back && <BackLink to={back.to}>{back.label}</BackLink>}
      <div className="flex flex-wrap items-center justify-between gap-x-4 gap-y-3">
        <div className="min-w-0">
          <h1 className={PAGE_TITLE_CLASS}>{title}</h1>
          {subtitle && <p className={cn("mt-1 text-sm text-slate-500")}>{subtitle}</p>}
        </div>
        {actions}
      </div>
    </div>
  )
}
