import { useLayoutEffect, useState, type RefObject } from "react"

const GUTTER = 16

/**
 * Where a popover hangs from its trigger, in pixels from the trigger's left
 * edge, so that it stays inside both edges of the screen. `up` is set when
 * `height` does not fit below and there is more room above. Measured when it opens.
 */
export function usePopoverPlace(open: boolean, triggerRef: RefObject<HTMLElement | null>, { width, height, align = "start" }: { width: number; height: number; align?: "start" | "end" }) {
  const [place, setPlace] = useState({ left: 0, up: false })
  useLayoutEffect(() => {
    if (!open || !triggerRef.current) return
    const box = triggerRef.current.getBoundingClientRect()
    const shown = Math.min(width, window.innerWidth - GUTTER * 2)
    const wanted = align === "end" ? box.right - shown : box.left
    const left = Math.max(GUTTER, Math.min(wanted, window.innerWidth - GUTTER - shown)) - box.left
    const below = window.innerHeight - box.bottom - GUTTER
    setPlace({ left, up: below < height && box.top - GUTTER > below })
  }, [open, triggerRef, width, height, align])
  return place
}
