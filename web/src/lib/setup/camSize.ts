import { parseSizeGiB, sizeUnitOf } from "./sizes"

// The dashcam drive size: the wizard's warnings and the 24-hour recording
// option. Tesla software 2026.14 or later keeps up to 24 hours of recent
// clips on a drive of 1 TB or more (about 1 hour on small drives).

/**
 * The 24-hour dashcam size: 1100 GiB is about 1.18e12 bytes, above 1 TB
 * (1e12) by 18% and above 1 TiB by 7%, so the drive the car sees is over
 * 1 TB by either definition after the partition offset and exFAT overhead;
 * and it leaves most of a 2 TB SSD for snapshots, well under the 2 TB MBR
 * limit of a drive image.
 */
export const RECORDING_24H_SIZE = "1100G"
const RECORDING_24H_GIB = 1100

/** From this size on the car records 24 hours, and the 80/100 GB warnings don't apply. */
export const RECORDING_24H_MIN_GIB = 1000

// The same numbers as crates/setup/src/disk_images.rs (snapshot_floor_kb).
const LARGE_CAM_GIB = 512
const CAR_WRITE_GIB_PER_HOUR = 42
const SNAPSHOT_HOURS = 4

export function is24h(raw: string | undefined): boolean {
  return parseSizeGiB(raw) >= RECORDING_24H_MIN_GIB
}

/** The wizard's dashcam size warnings, for sizes below 24-hour recording. */
export function camWarning(raw: string): string | undefined {
  const unit = sizeUnitOf(raw)
  if (unit === "M" || unit === "K") return undefined
  const size = parseSizeGiB(raw)
  if (!Number.isFinite(size) || size >= RECORDING_24H_MIN_GIB) return undefined
  if (size >= 100) return "Large dashcam sizes leave very little room for snapshots. The car saves ~1 hour of recent footage and rotates it. If there's not enough free space for snapshots, you won't see clips beyond the last hour. We recommend 40-60 GB for dashcam and leaving the rest for snapshots."
  if (size >= 80) return "Consider leaving more space for snapshots. If the dashcam partition is too large, the car's recent clips may not save properly."
  return undefined
}

/**
 * A dashcam drive of 1 TB or more on FAT32: Tesla asks for exFAT on drives
 * this large. Setup warns too, but only once it runs.
 */
export function largeFat32Warning(raw: string | undefined, useExfat: string | undefined): string | undefined {
  if (!is24h(raw) || useExfat === "true") return undefined
  return "A dashcam drive of 1 TB or more needs exFAT: turn on exFAT, or the car may not use it for 24-hour recording."
}

/** Setup's unused padding: 10% of the partition, 2-10 GB. */
export function paddingGiB(totalGiB: number): number {
  return Math.min(10, Math.max(2, totalGiB / 10))
}

/** Space setup keeps free for snapshots beside a dashcam drive this large. */
export function snapshotFloorGiB(totalGiB: number, camGiB: number): number {
  return camGiB < LARGE_CAM_GIB ? 0 : 10 + totalGiB / 33 + SNAPSHOT_HOURS * CAR_WRITE_GIB_PER_HOUR
}

/** Whether a 24-hour dashcam drive and the other drives fit, as setup checks it. */
export function recording24hFits(totalGiB: number | undefined, otherGiB: number): boolean {
  if (!totalGiB || !Number.isFinite(otherGiB)) return false
  return RECORDING_24H_GIB + otherGiB + snapshotFloorGiB(totalGiB, RECORDING_24H_GIB) <= totalGiB - paddingGiB(totalGiB)
}

/**
 * The data partition's size in GiB: a chosen drive's size less the 2 GB
 * /mutable partition and ~1% for the filesystem, else the mounted
 * partition's size. Undefined when neither is known.
 */
export function estimateBackingGiB(deviceSizeGb: string | number | undefined, mountedTotalBytes: number | undefined): number | undefined {
  const device = typeof deviceSizeGb === "string" ? parseFloat(deviceSizeGb) : deviceSizeGb
  if (device && Number.isFinite(device) && device > 0) return Math.max(0, device * 0.99 - 1.9)
  if (mountedTotalBytes && mountedTotalBytes > 0) return mountedTotalBytes / 2 ** 30
  return undefined
}

/** The GiB of the drives other than the dashcam's. */
export function otherDrivesGiB(data: Record<string, string | undefined>): number {
  return ["MUSIC_SIZE", "LIGHTSHOW_SIZE", "BOOMBOX_SIZE"].reduce((sum, key) => sum + (parseSizeGiB(data[key]) || 0), 0)
}

/** The note shown with a 24-hour dashcam size instead of a warning. */
export function recording24hNote(raw: string, totalGiB: number | undefined, otherGiB: number): string | undefined {
  if (!is24h(raw)) return undefined
  const left = totalGiB ? Math.floor(totalGiB - paddingGiB(totalGiB) - parseSizeGiB(raw) - otherGiB) : undefined
  const room = left && left > 0 ? `the remaining ~${left} GB` : "the remaining space"
  return `24-hour recording: on a drive this size the car keeps up to 24 hours of recent clips (Tesla software 2026.14 or later). The Pi takes hourly snapshots into ${room} and releases the oldest when space runs low.`
}

/**
 * The settings the 24-hour switch changes. On: the 24-hour size and exFAT.
 * Off: the dashcam size from before, or the 40 GB default.
 */
export function recording24hChange(on: boolean, previousCam: string | undefined): Record<string, string> {
  if (on) return { CAM_SIZE: RECORDING_24H_SIZE, USE_EXFAT: "true" }
  return { CAM_SIZE: previousCam && !is24h(previousCam) && parseSizeGiB(previousCam) > 0 ? previousCam : "40G" }
}
