import { buildConfigBody } from "./requestBody"
import { preferencesChanged } from "@/lib/preferences"
import type { DestructiveChange } from "./destructive"
import type { SetupFormData } from "./types"

export type ApplyOutcome =
  /** The config is saved and the setup run has started. */
  | { status: "started" }
  /** The config is saved; the setup run happens when the Pi next starts. */
  | { status: "pending" }
  /** The proposed drive sizes do not fit; nothing was saved. `message` is the server's text. */
  | { status: "space"; message: string }
  /** Drives would be erased that were not confirmed; nothing was started. */
  | { status: "confirm"; changes: DestructiveChange[] }
  | { status: "error"; message: string }

function putPreference(key: string, value: string): Promise<unknown> {
  return fetch("/api/config/preference", {
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ key, value }),
  }).then(() => preferencesChanged()).catch(() => {}) // best-effort
}

export interface Preflight {
  /** Why the drive sizes do not fit. */
  rejection: string | null
  /** What a run would erase, as the Pi sees its drives; `null` when it could not be asked. */
  erases: DestructiveChange[] | null
}

/** The `erases` of a reply, or `null` when it has none. */
function erasesOf(reply: unknown): DestructiveChange[] | null {
  const list = (reply as { erases?: unknown } | null)?.erases
  return Array.isArray(list) ? list as DestructiveChange[] : null
}

/**
 * Asks the Pi what a run would erase, and whether the proposed drive sizes
 * fit on the backingfiles
 * partition (after a 10% safety reserve capped at 2-10 GB, matching
 * disk_images::available_space_kb). The rejection is the server's
 * text, or `null` when they fit or it could not be checked: on a fresh
 * install where /backingfiles isn't mounted yet the server returns
 * checked=false, and a network blip is left for the real apply to surface.
 * `configData` is the body `buildConfigBody` makes.
 */
export async function preflightSetup(configData: Record<string, string>): Promise<Preflight> {
  try {
    const pfRes = await fetch("/api/setup/preflight", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(configData),
    })
    if (!pfRes.ok) return { rejection: null, erases: null }
    const pf = await pfRes.json()
    return { rejection: pf?.ok === false && pf?.error ? String(pf.error) : null, erases: erasesOf(pf) }
  } catch {
    return { rejection: null, erases: null }
  }
}

/** Starts a setup run of the saved config. `confirmed` as in `applySetup`. */
export async function startSetupRun(confirmed: string[] = []): Promise<ApplyOutcome> {
  try {
    const res = await fetch("/api/setup/run", confirmed.length
      ? { method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ confirm_erase: confirmed }) }
      : { method: "POST" })
    if (res.ok) return { status: "started" }
    const err = await res.json().catch(() => null)
    const changes = erasesOf(err)
    return changes ? { status: "confirm", changes } : { status: "error", message: err?.error || "Failed to start setup" }
  } catch (err) {
    return { status: "error", message: err instanceof Error ? err.message : "Unknown error" }
  }
}

/**
 * Saves the settings and starts a setup run: the free-space preflight (a
 * rejection is returned for the caller to show with a link to snapshot
 * management, never left to wedge the run mid-setup), the
 * config save, the preference saves, then the run itself. `onConfigSaved`
 * fires once the config is on the Pi and the run is about to start.
 * With `when` "restart" the run is left for the next time the Pi starts.
 * `confirmed` holds the ids of the erasures the owner agreed to. Any other is
 * sent back as "confirm"; the Pi checks the same again before it starts.
 */
export async function applySetup(
  dataToSave: SetupFormData, onConfigSaved?: () => void, when: "now" | "restart" = "now",
  confirmed: string[] = [],
): Promise<ApplyOutcome> {
  try {
    const configData = buildConfigBody(dataToSave)

    const { rejection, erases } = await preflightSetup(configData)
    if (rejection) return { status: "space", message: rejection }
    if (erases?.some((change) => !confirmed.includes(change.id ?? ""))) return { status: "confirm", changes: erases }

    const res = await fetch("/api/setup/config", {
      method: "PUT",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(configData),
    })
    if (!res.ok) throw new Error("Failed to save configuration")

    // Save backup location preference (stored separately from config)
    if (dataToSave._BACKUP_LOCATION) await putPreference("backup_location", dataToSave._BACKUP_LOCATION)

    // Save Community Features prefs (Wraps / Lock Chimes opt-in)
    const communityPrefPuts: Promise<unknown>[] = []
    if (dataToSave._community_wraps_enabled !== undefined) {
      communityPrefPuts.push(putPreference("community_wraps_enabled",
        dataToSave._community_wraps_enabled === "true" ? "enabled" : "disabled"))
    }
    if (dataToSave._community_chimes_enabled !== undefined) {
      communityPrefPuts.push(putPreference("community_chimes_enabled",
        dataToSave._community_chimes_enabled === "true" ? "enabled" : "disabled"))
    }
    if (communityPrefPuts.length > 0) {
      await Promise.all(communityPrefPuts)
      window.dispatchEvent(new CustomEvent("community-prefs-changed"))
    }

    if (when === "restart") {
      const laterRes = await fetch("/api/setup/run-on-restart", { method: "POST" })
      if (!laterRes.ok) {
        const err = await laterRes.json().catch(() => ({}))
        const changes = erasesOf(err)
        if (changes) return { status: "confirm", changes }
        throw new Error(err.error || "Failed to save the pending restart")
      }
      return { status: "pending" }
    }

    onConfigSaved?.()

    return await startSetupRun(confirmed)
  } catch (err) {
    return { status: "error", message: err instanceof Error ? err.message : "Unknown error" }
  }
}
