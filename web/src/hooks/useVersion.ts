import { useEffect, useState } from "react"
import { readVersion } from "@/lib/update/pageVersion"

/** Installed version; null while loading and "unknown" after failure. */
export function useVersion(): string | null {
  const [version, setVersion] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    readVersion()
      .then((data) => {
        if (!cancelled) setVersion(data.version || "unknown")
      })
      .catch(() => {
        if (!cancelled) setVersion("unknown")
      })
    return () => {
      cancelled = true
    }
  }, [])

  return version
}
