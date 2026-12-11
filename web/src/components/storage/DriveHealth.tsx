import { cn } from "@/lib/utils"
import { detailsLine, headline, kindLabel, type DriveHealthInfo, type SmartTool } from "./diskHealth"

function barTone(d: DriveHealthInfo): string {
  if (d.level === "failed" || (d.health_percent ?? 100) < 10) return "bg-red-400"
  if (d.level === "warning" || (d.health_percent ?? 100) < 30) return "bg-amber-400"
  return "bg-accent"
}

/** "Drive health: 87%" with a small bar, kind and model, and details. */
export function DriveHealthLine({ drive, tool, compact, alignEnd }: { drive: DriveHealthInfo; tool?: SmartTool | null; compact?: boolean; alignEnd?: boolean }) {
  const details = detailsLine(drive)
  const sub = [kindLabel(drive), drive.model].filter(Boolean).join(" · ")
  const pct = drive.health_percent
  return (
    <div className="min-w-0 text-xs" title={details || undefined} data-drive-health={drive.device}>
      <div className={cn("flex items-center gap-2", alignEnd && "justify-end")}>
        <span className="shrink-0 text-slate-400">Drive health:</span>
        {pct != null && (
          <span className="h-1.5 w-[80px] shrink-0 overflow-hidden rounded-full bg-white/[0.08]" aria-hidden>
            <i className={cn("block h-full rounded-full", barTone(drive))} style={{ width: `${pct}%` }} />
          </span>
        )}
        <span className={cn(
          "min-w-0 font-medium",
          drive.available ? "text-slate-100" : "text-slate-400",
          drive.level === "failed" && "text-red-300",
          drive.level === "warning" && "text-amber-300",
        )}>
          {headline(drive, tool)}
        </span>
      </div>
      <div className="mt-0.5 text-[11px] text-slate-500">{sub}</div>
      {!compact && details && <div className="mt-0.5 text-[11px] text-slate-500">{details}</div>}
      {compact && drive.level !== "ok" && drive.warnings.length > 0 && (
        <div className="mt-0.5 text-[11px] text-amber-300">{drive.warnings[0]}</div>
      )}
    </div>
  )
}
