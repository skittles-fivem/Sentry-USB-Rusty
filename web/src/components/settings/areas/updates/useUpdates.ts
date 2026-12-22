import { useEffect, useRef, useState } from "react"
import { wsClient } from "@/lib/ws"
import { readVersion } from "@/lib/update/pageVersion"
import { pollRestart, probeRestart } from "@/lib/update/restartWatch"
import { replyError } from "./useFileInstall"

// Checking for and installing updates.

export type UpdateStatus =
  | "idle"
  | "checking_internet"
  | "checking"
  | "downloading"
  | "installing"
  | "updating_scripts"
  | "restarting"
  | "reconnecting"
  | "done"
  | "error"

export interface ReleaseInfo {
  version: string
  release_url: string
  release_notes: string
}

interface UpdateReply {
  error?: string
  current_version?: string
  update_available?: boolean
  latest_version?: string
  release_url?: string
  release_notes?: string
  stable?: { available?: boolean } & ReleaseInfo
  prerelease?: { available?: boolean } & ReleaseInfo
  revert_stable?: ReleaseInfo
  /** On a developer build: the latest pre-release, when the Pi takes pre-releases. */
  revert_prerelease?: ReleaseInfo
  /** When the Pi last asked GitHub. */
  checked_at?: string
  /** An update is under way now, started here, from a file or by itself; `progress` is what it last said. */
  running?: boolean
  progress?: UpdateMessage
}

/** One `update_status` message. */
interface UpdateMessage { status?: string; message?: string; error?: string; output?: string; percent?: number | null }

/** The kernel's id of this start of the Pi, or null when it can't be read. */
async function readBootId(): Promise<string | null> {
  try {
    const response = await fetch("/api/system/version", { cache: "no-store" })
    return response.ok ? (await response.json()).boot_id || null : null
  } catch {
    return null
  }
}

function release(info: ReleaseInfo): ReleaseInfo {
  return { version: info.version, release_url: info.release_url, release_notes: info.release_notes }
}

/** The offers in a `/api/system/update-status` or `/check-update` reply. */
function offers(data: UpdateReply) {
  const stable = data.stable?.available ? release(data.stable)
    : data.update_available ? { version: data.latest_version ?? "", release_url: data.release_url ?? "", release_notes: data.release_notes ?? "" }
      : null
  return {
    stable,
    prerelease: data.prerelease?.available ? release(data.prerelease) : null,
    revert: data.revert_stable ? release(data.revert_stable) : null,
    revertPrerelease: data.revert_prerelease ? release(data.revert_prerelease) : null,
  }
}

/** A version ending in "d" (`2026.49.5d`) is a developer build. */
export function isDeveloperVersion(version: string | null): boolean {
  return !!version && /\dd$/.test(version.trim())
}

export function useUpdates({ includePrerelease }: { includePrerelease: boolean }) {
  const [version, setVersion] = useState<string | null>(null)
  const [developerBuild, setDeveloperBuild] = useState(false)
  const [installAgain, setInstallAgain] = useState(false)
  const [updateStatus, setUpdateStatus] = useState<UpdateStatus>("idle")
  const [updateError, setUpdateError] = useState<string | null>(null)
  const [updateMessage, setUpdateMessage] = useState<string | null>(null)
  const [installedVersion, setInstalledVersion] = useState<string | null>(null)
  const [checking, setChecking] = useState(false)
  const [stable, setStable] = useState<ReleaseInfo | null>(null)
  const [prerelease, setPrerelease] = useState<ReleaseInfo | null>(null)
  const [revert, setRevert] = useState<ReleaseInfo | null>(null)
  const [revertPrerelease, setRevertPrerelease] = useState<ReleaseInfo | null>(null)
  const [checkedAt, setCheckedAt] = useState<string | null>(null)
  /** The last failure was an install: its details are in the update log. */
  const [installFailed, setInstallFailed] = useState(false)
  const [showModal, setShowModal] = useState(false)
  const [downloadPercent, setDownloadPercent] = useState<number | null>(null)
  const initialRequest = useRef<AbortController | null>(null)
  const stopListening = useRef<(() => void) | null>(null)

  useEffect(() => () => stopListening.current?.(), [])

  useEffect(() => {
    let cancelled = false
    readVersion<{ version?: string; developer_build?: boolean; install_again?: boolean }>()
      .then((data) => {
        if (cancelled) return
        const installed = data.version || "unknown"
        setVersion(installed)
        setInstallAgain(data.install_again === true)
        setDeveloperBuild(typeof data.developer_build === "boolean" ? data.developer_build : isDeveloperVersion(installed))
      })
      .catch(() => { if (!cancelled) setVersion("unknown") })
    return () => { cancelled = true }
  }, [])

  useEffect(() => {
    if (!showModal || updateStatus !== "done") return
    const timer = setTimeout(() => setShowModal(false), 3000)
    return () => clearTimeout(timer)
  }, [showModal, updateStatus])

  /** Looks for updates. Resolves to the offers, or null when that failed. */
  async function check(): Promise<ReturnType<typeof offers> | null> {
    initialRequest.current?.abort()
    setChecking(true)
    setStable(null)
    setPrerelease(null)
    setRevert(null)
    setRevertPrerelease(null)
    setUpdateError(null)
    setInstallFailed(false)
    // The offers show only when idle: a failed install must not hide them.
    setUpdateStatus((now) => now === "error" ? "idle" : now)
    try {
      const url = "/api/system/check-update" + (includePrerelease ? "?include_prerelease=true" : "")
      const response = await fetch(url, { method: "POST" })
      if (!response.ok) throw new Error("Failed to check for updates")
      const data: UpdateReply = await response.json()
      if (data.error) {
        setUpdateError(data.error)
        return null
      }
      const found = offers(data)
      setCheckedAt(data.checked_at ?? null)
      setStable(found.stable)
      setPrerelease(found.prerelease)
      setRevert(found.revert)
      setRevertPrerelease(found.revertPrerelease)
      if (!found.stable && !found.prerelease && !found.revert && !found.revertPrerelease) {
        setUpdateStatus("done")
        setUpdateMessage(`You're up to date (${data.current_version || version})`)
        setTimeout(() => {
          setShowModal(false)
          setUpdateStatus("idle")
          setUpdateMessage(null)
        }, 4000)
      }
      return found
    } catch (error) {
      setUpdateError(error instanceof Error ? error.message : "Failed to check for updates")
      return null
    } finally {
      setChecking(false)
    }
  }

  async function install(targetVersion?: string) {
    initialRequest.current?.abort()
    stopListening.current?.()
    setUpdateStatus("checking_internet")
    setUpdateError(null)
    setInstallFailed(false)
    setUpdateMessage("Checking internet connection...")
    setShowModal(true)
    setDownloadPercent(null)
    // Version files change before reboot, so require a new kernel boot_id.
    // Missing boot IDs never prove success; the watchdog handles that case.
    const following = follow(targetVersion ?? null, await readBootId(), false)
    try {
      const checkResponse = await fetch("/api/system/check-internet")
      const checkData = await checkResponse.json()
      if (!checkData.connected) {
        following.cleanup()
        setShowModal(false)
        setUpdateStatus("error")
        setUpdateError("No internet connection. Connect to WiFi first.")
        setUpdateMessage(null)
        return
      }

      const response = await fetch("/api/system/update", {
        method: "POST",
        headers: targetVersion ? { "Content-Type": "application/json" } : {},
        body: targetVersion ? JSON.stringify({ version: targetVersion }) : undefined,
      })
      if (!response.ok) throw new Error(await replyError(response, "Failed to start update"))

      following.waitForRestart()
    } catch (error) {
      following.cleanup()
      setShowModal(false)
      setUpdateStatus("error")
      setUpdateError(error instanceof Error ? error.message : "Update failed")
      setInstallFailed(true)
      setUpdateMessage(null)
      setInstalledVersion(null)
      setRevert(null)
      setRevertPrerelease(null)
    }
  }

  /** An update that was already under way when this page opened: followed, never started. */
  async function resume(progress: UpdateMessage, signal: AbortSignal) {
    setUpdateStatus("installing")
    setUpdateMessage(null)
    setShowModal(true)
    const bootId = await readBootId()
    if (signal.aborted) return
    const following = follow(null, bootId, true)
    following.handle(progress)
    following.waitForRestart()
  }

  /**
   * Follows a running update to the end: its `update_status` messages, then
   * the restart. `expected` is the version it installs, null when unknown;
   * with `anyVersion` a new boot is enough then.
   */
  function follow(expected: string | null, preBootId: string | null, anyVersion: boolean) {
    // Retain the target version while the pre-reboot daemon serves the old one.
    const preUpdateVersion = version
    let newVersion = expected
    setInstalledVersion(newVersion)

    let sawRestartPending = false
    let enteredReconnect = false
    let reconnected = false
    let stopPoll: (() => void) | null = null
    let fallbackTimer: ReturnType<typeof setTimeout> | null = null
    let restartTimer: ReturnType<typeof setTimeout> | null = null
    let giveUpTimer: ReturnType<typeof setTimeout> | null = null

    // Fallback when no progress or restart event arrives over WebSocket.
    function waitForRestart() {
      if (enteredReconnect) return
      if (fallbackTimer) clearTimeout(fallbackTimer)
      fallbackTimer = setTimeout(enterReconnect, 120000)
    }

    function handle(message: UpdateMessage) {
      if (message.error) {
        cleanup()
        setShowModal(false)
        setUpdateStatus("error")
        setUpdateError(message.error)
        setInstallFailed(true)
        setUpdateMessage(null)
        return
      }
      if (enteredReconnect) return
      if (fallbackTimer) waitForRestart()
      if (message.status) {
        const statusMap: Record<string, UpdateStatus> = {
          checking_internet: "checking_internet",
          checking: "checking",
          remounting: "installing",
          downloading: "downloading",
          installing: "installing",
          updating_scripts: "updating_scripts",
          restarting: "restarting",
        }
        setUpdateStatus(statusMap[message.status] || "installing")
      }
      setDownloadPercent(message.status === "downloading" && typeof message.percent === "number" ? message.percent : null)
      if (message.status === "complete") {
        sawRestartPending = true
        const updated = message.output?.match(/Updated to (\S+?)\.?\s*$/)
        if (updated) {
          newVersion = updated[1]
          setInstalledVersion(newVersion)
        }
      }
      if (message.status === "restarting") {
        sawRestartPending = true
        // The boot-id gate rejects polls that arrive before reboot.
        restartTimer = setTimeout(enterReconnect, 3000)
      }
      if (message.message) setUpdateMessage(message.message)
    }
    const unsubscribe = wsClient.subscribe("update_status", (data: unknown) => handle(data as UpdateMessage))

    // A socket drop after restart begins is evidence to enter reconnect mode.
    const unsubscribeStatus = wsClient.onStatusChange((connected) => {
      if (!connected && sawRestartPending) enterReconnect()
    })

    function cleanup() {
      unsubscribe()
      unsubscribeStatus()
      stopPoll?.()
      for (const timer of [fallbackTimer, restartTimer, giveUpTimer]) if (timer) clearTimeout(timer)
    }

    function enterReconnect() {
      if (enteredReconnect) return
      enteredReconnect = true
      unsubscribeStatus()
      // Still listening: that the Pi did not restart is only known after
      // minutes, and can come later than the limit below.
      setUpdateStatus("reconnecting")
      setUpdateMessage("Waiting for device to come back online...")

      const norm = (value: string) => value.replace(/^v/, "")
      stopPoll = pollRestart(() => probeRestart(preBootId), (result) => {
        if (!result.back) return false
        if (result.signedOut) {
          // Back, but this browser has to sign in again.
          reconnected = true
          window.location.reload()
          return true
        }
        const polled = result.version || ""
        // Require both a proven reboot and the expected version.
        const versionOk = newVersion ? norm(polled) === norm(newVersion) : anyVersion || (Boolean(polled) && polled !== preUpdateVersion)
        if (!versionOk) return false
        reconnected = true
        unsubscribe()
        setStable(null)
        setPrerelease(null)
        setRevert(null)
        setRevertPrerelease(null)
        setUpdateStatus("done")
        setUpdateMessage(`Update complete — now running ${newVersion || polled || "latest"}`)
        setTimeout(() => {
          setShowModal(false)
          setUpdateStatus("idle")
          setUpdateMessage(null)
          setInstalledVersion(null)
          // Reload cached chunks and hooks against the installed backend.
          window.location.reload()
        }, 1500)
        return true
      })
      giveUpTimer = setTimeout(() => {
        if (!reconnected) {
          stopPoll?.()
          setShowModal(false)
          setUpdateStatus("idle")
          setUpdateMessage(null)
          setInstalledVersion(null)
          setUpdateError("Update may still be in progress. Refresh the page in a moment.")
          setInstallFailed(true)
        }
      }, 180000)
    }

    stopListening.current = cleanup
    return { handle, cleanup, waitForRestart }
  }

  const resumeRef = useRef(resume)
  useEffect(() => { resumeRef.current = resume })
  useEffect(() => {
    const controller = new AbortController()
    initialRequest.current = controller
    fetch("/api/system/update-status", { signal: controller.signal })
      .then((response) => {
        if (!response.ok) throw new Error("Could not read available updates. Check again.")
        return response.json()
      })
      .then((data: UpdateReply) => {
        if (controller.signal.aborted) return
        if (data.running && data.progress && !data.progress.error) void resumeRef.current(data.progress, controller.signal)
        const found = offers(data)
        setCheckedAt(data.checked_at ?? null)
        if (found.stable) setStable(found.stable)
        if (found.prerelease) setPrerelease(found.prerelease)
        if (found.revert) setRevert(found.revert)
        if (found.revertPrerelease) setRevertPrerelease(found.revertPrerelease)
      })
      .catch(() => { if (!controller.signal.aborted) setUpdateError("Could not read available updates. Check again.") })
    return () => controller.abort()
  }, [])

  const installing = updateStatus !== "idle" && updateStatus !== "error" && updateStatus !== "done"

  return {
    version, developerBuild, installAgain, updateStatus, updateError, updateMessage, installedVersion, checking, checkedAt, installFailed,
    stable, prerelease, revert, revertPrerelease, showModal, downloadPercent, installing,
    check, install, closeModal: () => setShowModal(false),
  }
}

export type Updates = ReturnType<typeof useUpdates>
