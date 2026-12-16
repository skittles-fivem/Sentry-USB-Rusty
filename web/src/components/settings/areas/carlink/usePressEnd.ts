import { useCallback, useEffect, useRef } from "react"

/**
 * Waits until no mouse button or finger is down, and its click has been made.
 * A line that comes or goes during a press moves the controls below it, and
 * the browser then drops the click.
 */
export function usePressEnd(): () => Promise<void> {
  const press = useRef<{ done: Promise<void>; end: () => void } | null>(null)
  useEffect(() => {
    const down = () => {
      if (press.current) return
      let end = () => {}
      const done = new Promise<void>((resolve) => { end = resolve })
      press.current = { done, end }
    }
    // The click comes right after the button is up.
    const up = () => setTimeout(() => {
      press.current?.end()
      press.current = null
    })
    window.addEventListener("pointerdown", down, true)
    window.addEventListener("pointerup", up, true)
    window.addEventListener("pointercancel", up, true)
    return () => {
      window.removeEventListener("pointerdown", down, true)
      window.removeEventListener("pointerup", up, true)
      window.removeEventListener("pointercancel", up, true)
      up()
    }
  }, [])
  return useCallback(() => press.current?.done ?? Promise.resolve(), [])
}
