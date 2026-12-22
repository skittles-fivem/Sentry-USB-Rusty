const API_BASE = "/api"

async function request<T>(path: string, options?: RequestInit): Promise<T> {
  const res = await fetch(`${API_BASE}${path}`, {
    headers: {
      "Content-Type": "application/json",
      ...options?.headers,
    },
    ...options,
  })
  if (!res.ok) {
    throw new Error(`API error: ${res.status} ${res.statusText}`)
  }
  return res.json() as Promise<T>
}

export interface ManagedStorageHealth {
  state: "healthy" | "recovering" | "warn" | "fail" | "unknown"
  message: string
  reserve_bytes: number
  free_bytes: number
  total_bytes: number
  cleanup_state: string
  cleanup_sampled_at?: number | null
  /** Space the snapshots hold beyond the drive images (bytes). */
  snapshot_bytes?: number
  snapshot_count?: number
}

export interface DiskIo {
  /** Kernel block device name, e.g. "mmcblk0p3". */
  device: string
  /** Bytes per second (not bits). */
  read_bps: number
  write_bps: number
  /** Share of wall time with I/O in flight, 0–100. */
  busy_percent: number
  read_total_bytes: number
  write_total_bytes: number
}

/** archiveloop's /run/sentryusb_wifi_pref.json (Settings > Network). */
export interface WifiPreferenceStatus {
  /** usb-live: "Both", the internal Wi-Fi connected as a live backup. */
  setting: "auto" | "usb" | "builtin" | "usb-live"
  /** The adapter the setting prefers, empty when none of that kind is present. */
  preferred: string
  backup: string
  /** The interface carrying the default route now. */
  in_use: string
  /** The backup carries the link because of `reason`. */
  backup_active: boolean
  /** The backup Sentry USB put on standby, if any. */
  standby: string
  reason: string
  /** Unix seconds when the backup took over. */
  since: number
  /** Why nothing switches now (hotspot, Travel Mode, ...), or "only one Wi-Fi adapter". */
  note: string
  /** Where the USB adapter was last seen, e.g. "1-1.2 (USB 2)". */
  usb_adapter: string
  usb_missing: boolean
  /** How long the preferred adapter must work before it is used again. */
  window_seconds: number
  /** "live" with "Both" (the backup stays connected), else "standby". */
  backup_mode?: "standby" | "live"
  backup_connected?: boolean
  /** The backup's own link check passed (gateway answering). */
  backup_healthy?: boolean
  backup_addr?: string
  /** "Both": the traffic was moved to the backup. */
  failed_over?: boolean
  failover_reason?: string
  /** Unix seconds when the traffic moved to the backup. */
  failover_since?: number
}

/** The last archive run with "Both": over one link or both, and how fast. */
export interface ArchiveLinksStatus {
  links: 1 | 2
  /** Bytes/s over both links (measured), 0 when not measured. */
  bps: number
  /** Bytes/s over the USB adapter alone. */
  single_bps: number
  /** Why one link only, else empty. */
  reason: string
  /** Unix seconds. */
  at: number
}

export interface PiStatus {
  cpu_temp: string
  /** CPU busy share across all cores since the previous status poll, 0–100; absent when unreadable. */
  cpu_percent?: number | null
  /** Throughput of the device holding /backingfiles since the previous status poll; absent when unavailable. */
  disk_io?: DiskIo | null
  num_snapshots: string
  snapshot_oldest: string
  snapshot_newest: string
  total_space: string
  free_space: string
  uptime: string
  drives_active: string
  /** UDC host-link state; unlike drives_active, "configured" confirms enumeration. */
  udc_state?: string
  /** Seconds since the car last wrote to cam_disk.bin, -1 when unknown. */
  cam_last_write_secs?: number
  wifi_adapters?: Array<{
    device: string
    ssid: string
    ip: string
    freq: string
    band?: string | null
    channel?: number | null
    connected: boolean
    strength: string
    signal_dbm?: number | null
    link_rx_mbps?: number | null
    link_tx_mbps?: number | null
    rx_bps: number
    tx_bps: number
    rate_state: string
    /** "usb" for a USB adapter, "builtin" for the board's own Wi-Fi. */
    kind?: "usb" | "builtin"
  }>
  /** The preferred Wi-Fi adapter switch, as archiveloop last reported it. */
  wifi_preference?: WifiPreferenceStatus
  archive_links?: ArchiveLinksStatus
  /** Sentry Mate turned Sentry Mode off and keep-awake leaves it off; absent when it does not. */
  sentry_hold?: { since_ms: number | null }
  wifi_ssid: string
  wifi_strength: string
  wifi_ip: string
  ether_ip: string
  ether_speed: string
  fan_speed: string
  /** Measured incoming 5V rail, in volts; absent when the sensor is unavailable. */
  supply_voltage?: number | null
  /** Amps the board draws, without devices on its USB ports; Pi 5 only. */
  board_amps?: number | null
  sbc_model?: string
  /** Negative dBm value parsed from iwconfig. */
  wifi_signal_dbm?: number
  wifi_rx_bps?: number
  wifi_tx_bps?: number
  ether_rx_bps?: number
  ether_tx_bps?: number
  wifi_rate_state?: string
  ether_rate_state?: string
  wifi_sample_age_ms?: number | null
  ether_sample_age_ms?: number | null
  sampled_at?: number
  storage_health?: ManagedStorageHealth
}

export interface DriveStats {
  latest_drive_end?: string | null
  drives_count: number
  routes_count: number
  processed_count: number
  total_distance_km: number
  total_distance_mi: number
  total_duration_ms: number
  fsd_engaged_ms: number
  fsd_distance_km: number
  fsd_distance_mi: number
  fsd_percent: number
  fsd_disengagements: number
  fsd_accel_pushes: number
  autosteer_engaged_ms: number
  autosteer_distance_km: number
  autosteer_distance_mi: number
  tacc_engaged_ms: number
  tacc_distance_km: number
  tacc_distance_mi: number
  assisted_percent: number
}

export interface ArchiveCycle {
  id: string
  cancelling: boolean
}

/** The long archive task running now (GET /api/drives/status → work). */
export interface WorkProgress {
  phase: "verifying" | "prehashing" | "waiting_manager" | string
  label: string
  done: number
  total: number
  /** How the clips were checked so far, e.g. "1,200 via Sentry Manager's record · 40 by quick check". */
  detail: string | null
  /** For a wait: when the next check happens. */
  next_check_unix: number | null
  started_unix: number
  updated_unix: number
  eta_seconds: number | null
}

/** How the last archive went and what the Pi waits for; absent when no archive is set up. */
export interface ArchiveState {
  wait: string
  since: number
  /** When it goes on by itself (unix seconds), for a retry or in Travel Mode. */
  until: number | null
  last: { result: string; reason?: string; finished_unix: number; files_archived: number; files_left: number | null } | null
}

export interface DriveStatus {
  archive_state?: ArchiveState | null
  work?: WorkProgress | null
  running: boolean
  routes_count: number
  processed_count: number
  phase?: string
  current?: number
  total?: number
  archiving?: boolean
  process_current?: number
  process_total?: number
  archive_cycle?: ArchiveCycle | null
  job_id?: string
  started_at?: number
  sampled_at?: number
  eta_seconds?: number | null
  eta_state?: string
  /** Bytes still to copy in this archive; null when the sizes could not be read. */
  bytes_remaining?: number | null
  process_eta_seconds?: number | null
  process_eta_state?: string
  process_job_id?: string
  process_started_at?: number
  process_sampled_at?: number
}

export interface EventMeta {
  timestamp?: string
  city?: string
  reason?: string
  camera?: string
  latitude?: string
  longitude?: string
}

export interface ClipGroup {
  name: string
  clips: ClipEntry[]
  hasMore?: boolean
}

export interface ClipEntry {
  date: string
  path: string
  files: string[]
  event?: EventMeta
  /** On the removable USB drive, which is away: it plays once it is back. */
  usb_away?: boolean
}

export interface StorageBreakdown {
  cam_size: number
  /** The car's own downloads (Tidal) on the dashcam drive; older Pis leave it out. */
  car_downloads_size?: number
  /** The same space per service, named as the car's folders are ("Tidal"). */
  car_downloads?: { name: string; size: number }[]
  music_size: number
  lightshow_size: number
  boombox_size: number
  snapshots_size: number
  total_space: number
  free_space: number
  storage_health?: ManagedStorageHealth
  /** Removable USB drive mode only: the space on each drive. */
  stores?: { store: "sd" | "usb"; active: boolean; mounted: boolean; total_space: number; free_space: number }[]
}

interface FSDDayStats {
  date: string
  dayName: string
  disengagements: number
  accelPushes: number
  fsdPercent: number
  drives: number
  fsdDistanceKm?: number
  fsdDistanceMi?: number
  totalDurationMs?: number
  fsdEngagedMs?: number
}

export interface FSDAnalytics {
  period: string
  period_start: string
  total_drives: number
  fsd_sessions: number
  fsd_percent: number
  today_percent: number
  best_day: string
  best_day_percent: number
  fsd_engaged_ms: number
  fsd_distance_km: number
  fsd_distance_mi: number
  total_distance_km: number
  total_distance_mi: number
  disengagements: number
  accel_pushes: number
  daily: FSDDayStats[]
  fsd_grade: string
  streak_days: number
  fsd_time_formatted: string
  avg_disengagements_per_drive: number
  avg_accel_pushes_per_drive: number
  autosteer_engaged_ms: number
  autosteer_distance_km: number
  autosteer_distance_mi: number
  tacc_engaged_ms: number
  tacc_distance_km: number
  tacc_distance_mi: number
  assisted_percent: number
}

export interface SafetyScoreBreakdown {
  score: number
  hardBrakePct: number
  aggrTurnPct: number
  speedingPct: number
  nightPct: number
  hardBrakePenalty: number
  aggrTurnPenalty: number
  speedingPenalty: number
  nightPenalty: number
  fsdSharePct: number
  fsdReliefPct: number
}

export interface SafetyDayStats {
  date: string
  dayName: string
  score: number | null
  drives: number
  distanceMi: number
  distanceKm: number
  hardBrakeEvents: number
  aggrTurnEvents: number
  speedingMs: number
  nightMi: number
  nightMs: number
  nightWeightedMs: number
  movingMs: number
  imuMovingMs: number
  manualMovingMs: number
  hardBrakeMs: number
  aggrTurnMs: number
  brakeAnyMs: number
  turnAnyMs: number
  coveragePct: number
  eligible: boolean
}

export interface SafetyAnalytics {
  modelId: string
  modelLabel: string
  period: string
  periodStart: string
  totalDrives: number
  scoredDrives: number
  compatibleDays: number
  compatibleDistanceMi: number
  totalNativeDistanceMi: number
  coveragePct: number
  unavailableFactors: string[]
  score: SafetyScoreBreakdown | null
  totalDistanceMi: number
  totalDistanceKm: number
  movingMs: number
  imuMovingMs: number
  nightMs: number
  nightWeightedMs: number
  manualMovingMs: number
  hardBrakeEvents: number
  hardBrakeMs: number
  aggrTurnEvents: number
  aggrTurnMs: number
  speedingMs: number
  brakeAnyMs: number
  turnAnyMs: number
  nightMi: number
  nightKm: number
  assistedPercent: number
  fsdDisengagements: number
  daily: SafetyDayStats[]
  bestDay: string
  bestDayScore: number | null
}

export interface TelemetryFrame {
  t: number
  lat: number
  lng: number
  speed_mps: number
  gear: number
  autopilot: number
  /** Accelerator pedal: a share (0-1) or a percentage (0-100), depending on the car. See accelPercent. */
  accel_pos: number
  // Sent by Sentry USB versions that read them from the video; absent before.
  /** Bits: 1 left blinker, 2 right blinker, 4 brake, 8 accelerator. */
  flags?: number
  accel_mps2_x?: number
  accel_mps2_y?: number
  steering_angle_deg?: number
}

export interface ClipTelemetry {
  frames: TelemetryFrame[]
  duration_sec: number
  has_gps: boolean
  has_autopilot: boolean
}

export const api = {
  cancelArchive: (cycleId: string) => request<{ success: boolean }>("/system/cancel-archive", {
    method: "POST",
    body: JSON.stringify({ cycle_id: cycleId }),
  }),
  // Travel Mode keeps the USB gadget connected while archiving. Omitted
  // optional cadence and retry flags leave their persisted values unchanged.
  getTravelMode: () =>
    request<{
      enabled: boolean
      half_snapshots: boolean
      fast_retry: boolean
      snapshot_interval_sec: number
    }>("/travel-mode/status"),
  setTravelMode: (enabled: boolean, halfSnapshots?: boolean, fastRetry?: boolean) =>
    request<{
      ok: boolean
      enabled: boolean
      half_snapshots: boolean
      fast_retry: boolean
      snapshot_interval_sec: number
    }>("/travel-mode", {
      method: "POST",
      body: JSON.stringify({
        enabled,
        ...(halfSnapshots === undefined ? {} : { half_snapshots: halfSnapshots }),
        ...(fastRetry === undefined ? {} : { fast_retry: fastRetry }),
      }),
    }),
  getStatus: (signal?: AbortSignal) => request<PiStatus>("/status", { signal }),
  getStorageBreakdown: (signal?: AbortSignal) => request<StorageBreakdown>("/status/storage", { signal }),
  getDriveStats: (signal?: AbortSignal) => request<DriveStats>("/drives/stats", { signal }),
  getDriveStatus: (signal?: AbortSignal) => request<DriveStatus>("/drives/status", { signal }),
  getFSDAnalytics: (period: string = "week") =>
    request<FSDAnalytics>(`/drives/fsd-analytics?period=${period}`),
  getSafetyAnalytics: (period: string = "month") =>
    request<SafetyAnalytics>(`/drives/safety-analytics?period=${period}`),
  getClipTelemetry: (clipPath: string, file: string, signal?: AbortSignal) =>
    request<ClipTelemetry>(`/clips/telemetry?path=${encodeURIComponent(clipPath)}&file=${encodeURIComponent(file)}`, { signal }),
}
