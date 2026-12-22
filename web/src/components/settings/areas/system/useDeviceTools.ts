import { useEffect, useRef, useState } from "react"
import type { PiStatus } from "@/lib/api"
import { archiveRunning, restartNote } from "@/lib/restartNote"
import { useRestart } from "@/lib/update/useRestart"

/**
 * The Pi's tools, as the old device strip had them: health check, speed
 * test, connecting the USB drives to the car, and restarting. Restarting
 * and disconnecting the drives are pressed twice: the first press asks.
 */
export function useDeviceTools(status: PiStatus | null, refreshStatus: () => Promise<void>) {
  const [healthOpen, setHealthOpen] = useState(false)
  const [speedOpen, setSpeedOpen] = useState(false)
  const [confirmRestart, setConfirmRestart] = useState(false)
  const [archiving, setArchiving] = useState(false)
  const reboot = useRestart(() => { void refreshStatus().catch(() => { /* the next poll shows it */ }) })
  const [toggling, setToggling] = useState(false)
  const [confirmDisconnect, setConfirmDisconnect] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const confirmTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  const disconnectTimer = useRef<ReturnType<typeof setTimeout> | null>(null)
  useEffect(() => () => {
    if (confirmTimer.current) clearTimeout(confirmTimer.current)
    if (disconnectTimer.current) clearTimeout(disconnectTimer.current)
  }, [])

  async function restart() {
    setError(null)
    reboot.clearError()
    if (!confirmRestart) {
      setConfirmRestart(true)
      setArchiving(false)
      void archiveRunning().then(setArchiving)
      confirmTimer.current = setTimeout(() => setConfirmRestart(false), 10000)
      return
    }
    if (confirmTimer.current) clearTimeout(confirmTimer.current)
    setConfirmRestart(false)
    await reboot.restart()
  }

  async function toggleUsb() {
    if (usbConnected === null) return
    setError(null)
    if (disconnectTimer.current) clearTimeout(disconnectTimer.current)
    // What the button said when it was pressed, whatever the drives do meanwhile.
    const connected = !(usbConnected || confirmDisconnect)
    if (!connected && !confirmDisconnect) {
      setConfirmDisconnect(true)
      disconnectTimer.current = setTimeout(() => setConfirmDisconnect(false), 10000)
      return
    }
    setConfirmDisconnect(false)
    setToggling(true)
    try {
      const response = await fetch("/api/system/toggle-drives", {
        method: "POST", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ connected }),
      })
      if (!response.ok) throw new Error((await response.json().catch(() => null))?.error)
    } catch (e) {
      setError((e instanceof Error && e.message) || `Could not ${connected ? "connect" : "disconnect"} the USB drives`)
    }
    try { await refreshStatus() } catch { /* the next poll shows it */ }
    setToggling(false)
  }

  const usbConnected = status ? status.drives_active === "yes" : null
  return {
    error: error ?? reboot.error,
    restartLabel: reboot.restarting ? "Rebooting…" : confirmRestart ? "Confirm Restart" : "Restart Pi",
    restarting: reboot.restarting,
    /** What the restart would interrupt, while it waits for the second press. */
    restartNote: confirmRestart ? restartNote({ archiving, cameraWroteSecs: status?.cam_last_write_secs }) : null,
    restart,
    usbLabel: confirmDisconnect ? "Stop recording and disconnect" : usbConnected === null ? "USB drives" : usbConnected ? "Disconnect from car" : "Connect to car",
    usbReady: usbConnected !== null,
    /** The car has no drive now, by the Pi's own word. */
    carWithoutDrive: usbConnected === false && !toggling,
    confirmDisconnect,
    toggling,
    toggleUsb,
    openHealth: () => setHealthOpen(true),
    openSpeed: () => setSpeedOpen(true),
    healthOpen,
    speedOpen,
    closeHealth: () => setHealthOpen(false),
    closeSpeed: () => setSpeedOpen(false),
  }
}

export type DeviceTools = ReturnType<typeof useDeviceTools>
