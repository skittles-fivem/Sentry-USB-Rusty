import { reloadHeld } from "@/lib/holdReload"

// Notices that the Pi runs another version than the one this page came from,
// and loads the new page: once per version, and only when nothing is lost.

const RELOADED_FOR = "sentryusb-reloaded-for"

/** The version this page was loaded with. */
let loaded: string | null = null
/** The Pi serves another page than this one, whatever the versions say. */
let stale = false
let reloading = false
let notice = false
/** Whether this page was compared with the one the Pi serves. */
let compared = false
/** The look at work. */
let look: AbortController | null = null
const listeners = new Set<() => void>()

function setNotice(value: boolean) {
  if (notice === value) return
  notice = value
  for (const listener of listeners) listener()
}

export function subscribeNotice(listener: () => void): () => void {
  listeners.add(listener)
  return () => { listeners.delete(listener) }
}

/** Whether to say that Sentry USB was updated. */
export function noticeShown(): boolean {
  return notice
}

/** Whether a look is still owed: the version or the page could not be read yet. */
export function pageUnchecked(): boolean {
  return !compared
}

/** Notes the reload for `version`; false when there was one, or it cannot be noted. */
function firstReloadFor(version: string): boolean {
  try {
    const done = JSON.parse(sessionStorage.getItem(RELOADED_FOR) ?? "[]") as string[]
    if (done.includes(version)) return false
    sessionStorage.setItem(RELOADED_FOR, JSON.stringify([...done, version]))
    return true
  } catch {
    return false
  }
}

/**
 * Whether the Pi serves another page than this one. The first version read
 * can come after an update (signed out, offline), and a browser may reopen a
 * tab from an old copy; the name of the page's program changes with its content.
 */
async function servesAnotherPage(signal?: AbortSignal): Promise<boolean> {
  const own = document.querySelector('script[type="module"][src^="/assets/"]')?.getAttribute("src")
  if (!own) return false
  const response = await fetch("/", { cache: "no-store", signal })
  if (!response.ok) throw new Error(String(response.status))
  const page = await response.text()
  return page.includes('src="/assets/') && !page.includes(`"${own}"`)
}

/** Takes in a `/api/system/version` reply. Fails when the page could not be compared. */
async function noteVersion(reply: { version?: unknown; running_version?: unknown }, signal?: AbortSignal): Promise<void> {
  // The version file changes before the restart, while the old program still
  // serves the old page. A Pi without `running_version` only has the file's.
  const version = String(reply.running_version || reply.version || "").trim()
  if (!version || reloading) return
  // Several readers ask when the page loads: one comparison is enough. A look
  // makes its own, because an older one may hang on a Pi that went away.
  const first = loaded === null
  loaded ??= version
  if (!compared && version === loaded && (first || signal)) {
    if (await servesAnotherPage(signal)) stale = true
    compared = true
  }
  if (reloading) return
  if (!stale && version === loaded) {
    setNotice(false)
  } else if (!reloadHeld() && firstReloadFor(version)) {
    reloading = true
    window.location.reload()
  } else {
    setNotice(true)
  }
}

async function fetchVersion(signal?: AbortSignal) {
  const response = await fetch("/api/system/version", { cache: "no-store", signal })
  if (!response.ok) throw new Error(String(response.status))
  return response.json()
}

/** Reads what the Pi says about its version. Every reader goes through here, so the page notices a new one. */
export async function readVersion<T extends { version?: string }>(): Promise<T> {
  const reply = await fetchVersion()
  if (reply && typeof reply === "object") noteVersion(reply).catch(() => {}) // The next look tries again.
  return reply
}

/**
 * Looks whether the Pi was updated. A new look replaces the one at work, which
 * may still be waiting for a Pi that was restarting.
 */
export async function checkVersion(): Promise<void> {
  look?.abort()
  const own = look = new AbortController()
  const timeout = setTimeout(() => own.abort(), 15000)
  try {
    const reply = await fetchVersion(own.signal)
    if (reply && typeof reply === "object") await noteVersion(reply, own.signal)
  } catch {
    // Signed out or offline: the next look tries again.
  } finally {
    clearTimeout(timeout)
    if (look === own) look = null
  }
}

/** For tests: a freshly loaded page. */
export function resetPageVersionForTests() {
  loaded = null
  stale = compared = reloading = notice = false
  look?.abort()
  look = null
}
