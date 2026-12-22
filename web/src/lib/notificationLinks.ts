import { settingsHref } from "./settings/areas"

export interface EventLink { label: string; to: string }

const FOOTAGE: EventLink = { label: "Open Footage", to: settingsHref({ area: "footage" }) }

/** The page that shows or fixes what an event is about. */
const LINKS: Record<string, EventLink> = {
  update: { label: "Install", to: settingsHref({ area: "updates" }) },
  archive_error: { label: "See the log", to: "/logs?tab=archiveloop" },
  keep_awake_failure: { label: "Keep awake", to: settingsHref({ area: "car", row: "car-keep-awake-method" }) },
  drives: { label: "Open Drives", to: "/drives" },
  temperature: { label: "Open System", to: settingsHref({ area: "system" }) },
  battery_heat: { label: "Open Schedules", to: "/schedules" },
  car_unlocked: { label: "See the Pi log", to: settingsHref({ area: "sentry-mate-control", row: "carlink-log" }) },
  car_key: { label: "Pair again", to: settingsHref({ area: "car", row: "car-ble-pairing" }) },
  usb_drive: { label: "Open USB drive", to: settingsHref({ area: "footage", row: "usb-drive-state" }) },
  snapshot_gap: { label: "Open Snapshots", to: "/snapshots" },
  snapshot_health: { label: "Open Snapshots", to: "/snapshots" },
  storage_pressure: FOOTAGE,
  storage_repair: FOOTAGE,
  drive_absent: { label: "See the log", to: "/logs?tab=archiveloop" },
  gadget_stall: { label: "See the log", to: "/logs?tab=archiveloop" },
}

export function eventLink(type: string): EventLink | null {
  return Object.hasOwn(LINKS, type) ? LINKS[type] : null
}
