import type { SetupFormData } from "@/lib/setup/types"
import { SETTINGS_META } from "./meta"

export interface RawConfigEntry {
  value: string
  active: boolean
}

/**
 * What the configuration file editor changed since `before`: a key turned off
 * or removed is "". `stage` holds what only a setup run applies, so it goes
 * through Review & apply and its data-loss check; `save` is written now.
 */
export function rawConfigEdits(before: Record<string, RawConfigEntry>, after: Record<string, RawConfigEntry>): { save: SetupFormData; stage: SetupFormData } {
  const held = (entry: RawConfigEntry | undefined) => entry?.active ? entry.value : ""
  const save: SetupFormData = {}
  const stage: SetupFormData = {}
  for (const key of new Set([...Object.keys(before), ...Object.keys(after)])) {
    const value = held(after[key])
    if (value === held(before[key])) continue
    const meta = Object.hasOwn(SETTINGS_META, key) ? SETTINGS_META[key] : undefined
    // SETTINGS_META has every key only a setup run reads. Another one is read
    // where it is used, so it needs no run. Review & apply lists no quiet one.
    if (meta?.kind === "setup" && !meta.quiet) stage[key] = value
    else save[key] = value
  }
  return { save, stage }
}
