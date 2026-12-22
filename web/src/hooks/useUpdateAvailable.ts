import { useEffect, useState } from "react"

interface UpdateInfo {
  available: boolean
  latestVersion?: string
}

interface UpdateReply {
  update_available?: boolean
  latest_version?: string
  stable?: { available?: boolean; version?: string }
  prerelease?: { available?: boolean; version?: string }
}

/**
 * The update on offer. The Pi names a pre-release only when pre-releases or a
 * custom update source are chosen, so one that is there counts too.
 */
export function updateOnOffer(data: UpdateReply): UpdateInfo {
  if (data.stable?.available || data.update_available) return { available: true, latestVersion: data.stable?.version || data.latest_version || undefined }
  if (data.prerelease?.available) return { available: true, latestVersion: data.prerelease.version || undefined }
  return { available: false, latestVersion: data.latest_version || undefined }
}

export function useUpdateAvailable(): UpdateInfo {
  const [info, setInfo] = useState<UpdateInfo>({ available: false })

  useEffect(() => {
    function check() {
      fetch("/api/system/update-status")
        .then((r) => r.json())
        .then((data: UpdateReply) => setInfo(updateOnOffer(data)))
        .catch(() => {})
    }

    check()
    const interval = setInterval(check, 5 * 60 * 1000)
    return () => clearInterval(interval)
  }, [])

  return info
}
