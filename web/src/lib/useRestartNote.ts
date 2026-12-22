import { useCallback, useEffect, useState } from "react"
import { api } from "./api"
import { archiveRunning, carRecording, restartNote } from "./restartNote"

export interface RestartFacts {
  note: string
  /** An archive runs or the car is recording now. */
  interrupts: boolean
}

async function readFacts(): Promise<RestartFacts> {
  const [archiving, cameraWroteSecs] = await Promise.all([
    archiveRunning(),
    api.getStatus().then((status) => status.cam_last_write_secs).catch(() => undefined),
  ])
  return { note: restartNote({ archiving, cameraWroteSecs }), interrupts: archiving || carRecording(cameraWroteSecs) }
}

/**
 * What a restart would interrupt, read once when shown and again by `check`.
 * What could not be read counts as nothing to interrupt: it never blocks.
 */
export function useRestartNote() {
  const [facts, setFacts] = useState<RestartFacts | null>(null)
  const check = useCallback(async () => {
    const next = await readFacts()
    setFacts(next)
    return next
  }, [])
  useEffect(() => {
    let active = true
    void readFacts().then((next) => { if (active) setFacts(next) })
    return () => { active = false }
  }, [])
  return { facts, check }
}
