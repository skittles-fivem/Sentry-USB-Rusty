/** One drive's health (GET /api/storage/health → `disk_health.drives[]`). */
export interface DriveHealthInfo {
  device: string
  /** "footage" (holds the car's drive images) and/or "system". */
  roles: string[]
  kind: "nvme" | "ssd" | "hdd" | "emmc" | "sd" | "unknown" | string
  transport: string
  model: string | null
  /** Whether the drive gave a health reading at all. */
  available: boolean
  /** Life left, 0–100, when the drive reports wear. */
  health_percent: number | null
  source: string | null
  level: "ok" | "warning" | "failed" | "unknown" | string
  smart_passed: boolean | null
  power_on_hours: number | null
  /** Written in the drive's life, and its temperature (NVMe, newer servers only). */
  written_bytes?: number | null
  temp_c?: number | null
  warnings: string[]
  reason: string | null
  checked_at: number
  /** No reading only because smartmontools isn't installed (newer servers only). */
  needs_tool?: boolean
}

/** smartmontools on the Pi, which the server installs by itself when missing. */
export interface SmartTool {
  state: "installed" | "missing" | "installing" | "failed" | string
  /** Why the last automatic install failed. */
  error?: string
  /** Automatic install is on (AUTO_INSTALL_SMARTMONTOOLS isn't "no"). */
  auto?: boolean
}

export interface DiskHealth {
  checked_at: number | null
  /** A check is running on the server (newer servers only). */
  refreshing?: boolean
  drives: DriveHealthInfo[]
  /** smartmontools' install state (newer servers only). */
  tool?: SmartTool
}

/** Whether smartmontools is being installed on the server right now. */
export function toolInstalling(disk: DiskHealth | null): boolean {
  return disk?.tool?.state === "installing"
}

/**
 * Whether to ask again shortly: never checked yet, a check is running, or
 * smartmontools is being installed (its outcome, and the reading after it,
 * then show without a reload).
 */
export function needsRecheck(disk: DiskHealth | null): boolean {
  return disk != null && (disk.refreshing === true || disk.checked_at == null || disk.drives.length === 0 || toolInstalling(disk))
}

/** `disk_health` from a /api/storage/health body; null on older servers. */
export function diskHealthOf(body: unknown): DiskHealth | null {
  const d = (body as { disk_health?: DiskHealth } | null)?.disk_health
  return d && Array.isArray(d.drives) ? d : null
}

/**
 * The drive that holds the car's footage, if it was checked. With a removable
 * USB car drive that is the USB drive: the SD card behind it is only the
 * fallback, and SD cards report no health.
 */
export function footageDrive(disk: DiskHealth | null): DriveHealthInfo | null {
  return disk?.drives.find((d) => d.roles.includes("usb")) ?? disk?.drives.find((d) => d.roles.includes("footage")) ?? null
}

const KIND: Record<string, string> = {
  nvme: "NVMe SSD",
  ssd: "SSD",
  hdd: "Hard drive",
  emmc: "eMMC",
  sd: "SD card",
}

export function kindLabel(d: DriveHealthInfo): string {
  const kind = KIND[d.kind] ?? "Drive"
  return d.transport === "usb" && d.kind !== "sd" ? `${kind} (USB)` : kind
}

function sourceLabel(source: string): string {
  if (source === "nvme-percentage-used") return "NVMe Percentage Used"
  if (source === "emmc-life-time") return "eMMC life-time estimate (10% steps)"
  const attr = /^ata-attr-(\d+)$/.exec(source)
  return attr ? `SMART attribute ${attr[1]}` : source
}

/** Source, wear, temperature and warnings, as one line. */
export function detailsLine(d: DriveHealthInfo): string {
  const parts: string[] = []
  if (d.source) parts.push(`From ${sourceLabel(d.source)}`)
  if (d.smart_passed != null) parts.push(`SMART ${d.smart_passed ? "passed" : "FAILED"}`)
  if (d.power_on_hours != null) parts.push(`${d.power_on_hours.toLocaleString("en-US")} h powered on`)
  if (d.written_bytes != null) parts.push(`${(d.written_bytes / 1e12).toFixed(1)} TB written`)
  if (d.temp_c != null) parts.push(`${d.temp_c} °C`)
  parts.push(...d.warnings)
  return parts.join(" · ")
}

/** Why a drive that needs smartmontools has no reading, from the install state; null to use the drive's own reason. */
export function toolLine(tool: SmartTool | null | undefined): string | null {
  if (tool?.state === "installing") return "Installing smartmontools…"
  if (tool?.state === "failed") {
    return `smartmontools couldn't be installed${tool.error ? ` (${tool.error})` : ""}; it will retry`
  }
  if (tool?.state === "missing" && tool.auto) return "smartmontools isn't installed yet; it will be installed automatically"
  // "installed": the next check reads the drive.
  if (tool?.state === "installed") return "smartmontools installed; reading the drive's health…"
  return null
}

/** The headline: "87%", "SMART passed", or why there's no reading. */
export function headline(d: DriveHealthInfo, tool?: SmartTool | null): string {
  if (d.health_percent != null) return `${d.health_percent}%`
  if (!d.available && d.needs_tool) return toolLine(tool) ?? d.reason ?? "Drive doesn't report health"
  if (!d.available) return d.reason ?? "Drive doesn't report health"
  if (d.smart_passed === false) return "SMART: failing"
  if (d.smart_passed === true) return "SMART: passed"
  return "No wear reading"
}
