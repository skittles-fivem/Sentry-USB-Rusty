import { useEffect, useSyncExternalStore } from "react"
import { watchTyping } from "@/lib/holdReload"
import { checkVersion, noticeShown, pageUnchecked, subscribeNotice } from "@/lib/update/pageVersion"
import { wsClient } from "@/lib/ws"

/**
 * Looks for a new version when the Pi is back or the tab is shown again. The
 * page then reloads itself; this says so instead when a reload could lose something.
 */
export function UpdatedNotice() {
  const shown = useSyncExternalStore(subscribeNotice, noticeShown)

  useEffect(() => {
    let dropped = false
    const stopTyping = watchTyping()
    const stopSocket = wsClient.onStatusChange((connected) => {
      // Also on the first connection, when the Pi was away while the page loaded.
      if (connected && (dropped || pageUnchecked())) void checkVersion()
      dropped = !connected
    })
    const onVisible = () => { if (!document.hidden) void checkVersion() }
    document.addEventListener("visibilitychange", onVisible)
    return () => {
      stopTyping()
      stopSocket()
      document.removeEventListener("visibilitychange", onVisible)
    }
  }, [])

  if (!shown) return null
  return (
    <div role="status" className="fixed left-1/2 top-16 z-[1500] flex -translate-x-1/2 items-center gap-3 whitespace-nowrap rounded-lg border border-blue-500/30 bg-slate-900 px-4 py-2 text-sm text-slate-200 shadow-lg md:top-4">
      Sentry USB was updated
      <button type="button" onClick={() => window.location.reload()}
        className="rounded-md bg-blue-500/15 px-3 py-1 text-xs font-medium text-blue-400 transition-colors hover:bg-blue-500/25">
        Reload
      </button>
    </div>
  )
}
