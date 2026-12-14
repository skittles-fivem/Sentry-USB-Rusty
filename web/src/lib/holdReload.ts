import { useEffect } from "react"

// What the page must not lose by reloading itself: anything typed or changed
// and not yet saved, an open dialog, and work that says it is running.

const checks = new Set<() => boolean>()
const changed = new Set<Element>()

/** Holds reloads back while `check` is true. Returns the function that stops asking it. */
export function holdReloadWhile(check: () => boolean): () => void {
  checks.add(check)
  return () => { checks.delete(check) }
}

/** Holds reloads back while the component is shown and `active` is true. */
export function useHoldReload(active: boolean) {
  useEffect(() => (active ? holdReloadWhile(() => true) : undefined), [active])
}

/** Remembers the boxes the user changed. Returns the function that stops it. */
export function watchTyping(): () => void {
  const onChange = (event: Event) => { changed.add(event.target as Element) }
  document.addEventListener("input", onChange, true)
  document.addEventListener("change", onChange, true)
  return () => {
    document.removeEventListener("input", onChange, true)
    document.removeEventListener("change", onChange, true)
    changed.clear()
  }
}

const TYPING = "textarea, select, [contenteditable=''], [contenteditable='true'], " +
  "input:not([type=checkbox], [type=radio], [type=range], [type=button], [type=submit], [type=file])"

/** Whether a reload now could lose something. */
export function reloadHeld(): boolean {
  for (const check of checks) if (check()) return true
  // A box that left the page took its text with it.
  for (const box of changed) if (!box.isConnected) changed.delete(box)
  return changed.size > 0
    || !!document.activeElement?.matches(TYPING)
    || !!document.querySelector('[role="dialog"]')
}
