import { api } from "./api"

/** The car writes a clip every minute while it records. */
const RECORDING_SECONDS = 90

export function carRecording(cameraWroteSecs: number | undefined): boolean {
  return cameraWroteSecs !== undefined && cameraWroteSecs >= 0 && cameraWroteSecs <= RECORDING_SECONDS
}

/** What restarting now would interrupt. */
export function restartNote({ archiving, cameraWroteSecs }: { archiving: boolean; cameraWroteSecs?: number }): string {
  return [
    "The car's drive disconnects for a few minutes.",
    archiving && "An archive is running and will be cut off.",
    carRecording(cameraWroteSecs) && "The car is recording now.",
  ].filter(Boolean).join(" ")
}

/** Whether an archive runs. An unread answer counts as no: the general warning still shows. */
export async function archiveRunning(): Promise<boolean> {
  try { return (await api.getDriveStatus()).archiving === true } catch { return false }
}
