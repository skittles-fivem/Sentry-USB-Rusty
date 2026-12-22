import { Robot2Icon, ScheduleIcon, SettingsRemoteIcon, SpeedIcon, VerifiedUserIcon } from "@/components/icons"
import { useLocation, useNavigate } from "react-router-dom"
import { cn } from "@/lib/utils"
import { formatDistance, formatDuration, formatPercent } from "@/lib/drive-format"
import type { DriveSummary } from "@/types/drives"
import { DualPinBlock } from "./DualPinBlock"
import { MiniRouteMap } from "./MiniRouteMap"
import { TagPopover } from "./TagPopover"

interface DriveRowProps {
  drive: DriveSummary
  routePoints: [number, number][]
  routeStatus: "loading" | "ready" | "unavailable"
  metric: boolean
  selectMode: boolean
  selected: boolean
  onToggleSelected: (id: number) => void
  onTagsChange: (id: number, tags: string[]) => Promise<void>
}

export function DriveRow({
  drive,
  routePoints,
  routeStatus,
  metric,
  selectMode,
  selected,
  onToggleSelected,
  onTagsChange,
}: DriveRowProps) {
  const navigate = useNavigate()
  const { search } = useLocation()
  const onCardClick = () => {
    if (selectMode) {
      onToggleSelected(drive.id)
      return
    }
    // For "Back to drives": the same filters and page, at this row.
    navigate(`/drives/${encodeURIComponent(drive.startTime)}`, { state: { drivesSearch: search } })
  }

  const originLabel = drive.startLocation ?? formatGps(drive.startPoint) ?? "Unknown origin"
  const destinationLabel = drive.endLocation ?? formatGps(drive.endPoint) ?? "Unknown destination"
  const fsdDisplay = formatPercent(drive.fsdPercent)
  const fsdFull = drive.fsdPercent >= 100

  return (
    <div
      id={`drive-${drive.startTime}`}
      role="button"
      tabIndex={0}
      onClick={onCardClick}
      onKeyDown={(e) => {
        if (e.key === "Enter" || e.key === " ") {
          e.preventDefault()
          onCardClick()
        }
      }}
      className={cn(
        "group relative flex cursor-pointer flex-col gap-3 rounded-2xl sm:flex-row sm:items-stretch sm:gap-4 border bg-white/[0.025] p-4 transition-all",
        selected
          ? "border-emerald-400/40 bg-emerald-400/[0.05]"
          : "border-white/[0.06] hover:border-emerald-400/30 hover:bg-white/[0.04]",
      )}
    >
      <div className="flex min-w-0 flex-1 items-stretch gap-4">
      {selectMode && (
        <div className="flex items-center pr-1">
          <span
            aria-hidden
            className={cn(
              "flex h-5 w-5 items-center justify-center rounded border-2 transition-colors",
              selected
                ? "border-emerald-400 bg-emerald-400"
                : "border-white/30 bg-transparent",
            )}
          >
            {selected && (
              <svg viewBox="0 0 12 12" className="h-3 w-3 text-slate-950">
                <path
                  d="M2 6.5 L5 9.5 L10 3.5"
                  stroke="currentColor"
                  strokeWidth="2"
                  fill="none"
                />
              </svg>
            )}
          </span>
        </div>
      )}

      <div className="min-w-0 flex-1">
        <DualPinBlock
          origin={{
            label: originLabel,
            batteryPct: drive.batteryPctStart,
            timestamp: drive.startTime,
          }}
          destination={{
            label: destinationLabel,
            batteryPct: drive.batteryPctEnd,
            timestamp: drive.endTime,
          }}
        />
      </div>
      </div>

      <div className="flex w-full flex-row items-end justify-between gap-2 sm:w-auto sm:flex-col">
        <div className="flex min-w-0 flex-wrap items-center justify-start gap-1.5 sm:justify-end">
          <Chip>
            <SpeedIcon className="h-3.5 w-3.5" />
            {formatDistance(drive.distanceMi, drive.distanceKm, metric)}
          </Chip>
          <Chip>
            <ScheduleIcon className="h-3.5 w-3.5" />
            {formatDuration(drive.durationMs)}
          </Chip>
          {drive.summon ? (
            <Chip summon>
              <SettingsRemoteIcon className="h-3.5 w-3.5" />
              Summon
            </Chip>
          ) : (
            <Chip emphasis>
              <Robot2Icon className="h-3.5 w-3.5" />
              FSD {fsdDisplay}%
              {fsdFull && (
                <span className="ml-0.5 text-amber-300" aria-hidden>
                  ★
                </span>
              )}
            </Chip>
          )}
          {typeof drive.safetyScore === "number" && (
            <Chip
              title="Tesla v2.2 Estimate for this drive"
              className={
                drive.safetyScore >= 90
                  ? "bg-emerald-400/15 text-emerald-200 ring-emerald-400/20"
                  : drive.safetyScore >= 70
                    ? "bg-sky-400/15 text-sky-200 ring-sky-400/20"
                    : drive.safetyScore >= 40
                      ? "bg-amber-400/15 text-amber-200 ring-amber-400/20"
                      : "bg-red-400/15 text-red-200 ring-red-400/20"
              }
            >
              <VerifiedUserIcon className="h-3.5 w-3.5" />
              {Math.round(drive.safetyScore)}
            </Chip>
          )}
        </div>
        {/* On phones a named tag pill sits above the map so the chips keep
            room for two per line instead of stacking one per line. */}
        <div
          className={cn(
            "flex shrink-0 gap-2 sm:flex-row sm:items-end",
            drive.tags?.length ? "flex-col items-end" : "flex-row items-end",
          )}
        >
          <div
            onClick={(e) => e.stopPropagation()}
            onKeyDown={(e) => e.stopPropagation()}
          >
            <TagPopover
              tags={drive.tags ?? []}
              onChange={(tags) => onTagsChange(drive.id, tags)}
            />
          </div>
          <MiniRouteMap status={routeStatus} points={routePoints} source={drive.source} />
        </div>
      </div>
    </div>
  )
}

interface ChipProps {
  children: React.ReactNode
  title?: string
  emphasis?: boolean
  summon?: boolean
  /** Explicit color classes (bg/text/ring); overrides the variant flags. */
  className?: string
}

function Chip({ children, title, emphasis, summon, className }: ChipProps) {
  return (
    <span
      title={title}
      className={cn(
        "inline-flex items-center gap-1 rounded-full px-2 py-0.5 text-xs font-medium tabular-nums ring-1 ring-inset",
        className ??
          (summon
            ? "bg-violet-400/15 text-violet-200 ring-violet-400/20"
            : emphasis
              ? "bg-emerald-400/15 text-emerald-200 ring-emerald-400/20"
              : "bg-white/5 text-slate-300 ring-white/10"),
      )}
    >
      {children}
    </span>
  )
}

function formatGps(point: [number, number] | null): string | null {
  if (!point) return null
  return `${point[0].toFixed(4)}, ${point[1].toFixed(4)}`
}
