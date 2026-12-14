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
let checking: Promise<void> | null = null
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
async function servesAnotherPage(): Promise<boolean> {
  const own = document.querySelector('script[type="module"][src^="/assets/"]')?.getAttribute("src")
  if (!own) return false
  const response = await fetch("/", { cache: "no-store" })
  if (!response.ok) throw new Error(String(response.status))
  const page = await response.text()
  return page.includes('src="/assets/') && !page.includes(`"${own}"`)
}

/** Takes in a `/api/system/version` reply. */
async function noteVersion(reply: { version?: unknown; running_version?: unknown }): Promise<void> {
  // The version file changes before the restart, while the old program still
  // serves the old page. A Pi without `running_version` only has the file's.
  const version = String(reply.running_version || reply.version || "").trim()
  if (!version || reloading) return
  if (loaded === null) {
    loaded = version
    try {
      stale = await servesAnotherPage()
    } catch {
      loaded = null // Not known yet: the next read tries again.
      return
    }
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

/** Reads what the Pi says about its version. Every reader goes through here, so the page notices a new one. */
export async function readVersion<T extends { version?: string }>(signal?: AbortSignal): Promise<T> {
  const response = await fetch("/api/system/version", { cache: "no-store", signal })
  if (!response.ok) throw new Error(String(response.status))
  const reply = await response.json()
  if (reply && typeof reply === "object") void noteVersion(reply)
  return reply
}

/** Looks whether the Pi was updated. One look at a time. */
export function checkVersion(): Promise<void> {
  checking ??= readVersion(AbortSignal.timeout(15000))
    .then(() => {}, () => {}) // Signed out or offline: the next look tries again.
    .finally(() => { checking = null })
  return checking
}

/** For tests: a freshly loaded page. */
export function resetPageVersionForTests() {
  loaded = null
  stale = reloading = notice = false
  checking = null
}
