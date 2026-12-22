import { useEffect, useRef, useState } from "react"
import { ProgressActivityIcon, SpeedIcon } from "@/components/icons"
import { Modal } from "@/components/ui/Modal"
import { speedMeaning } from "@/lib/speedMeaning"

// Long enough for a steady number, short enough not to keep the Pi and its Wi-Fi busy.
const TEST_MS = 10_000

/** Bytes so far and how long they took, over every download of one test. */
interface Tally { bytes: number; ms: number }
const mbpsOf = ({ bytes, ms }: Tally) => (bytes * 8) / (ms / 1000) / 1_000_000

async function measureOnce(signal: AbortSignal, before: Tally, onProgress: (tally: Tally) => void): Promise<Tally> {
  const response = await fetch("/api/system/speedtest", { signal })
  if (signal.aborted) { await response.body?.cancel(); return before }
  if (!response.ok || !response.body) throw new Error("Speed test failed")
  const reader = response.body.getReader()
  const cancel = () => { void reader.cancel().catch(() => {}) }
  signal.addEventListener("abort", cancel, { once: true })
  const started = Date.now()
  let bytes = 0
  let lastUpdate = started
  const tally = () => ({ bytes: before.bytes + bytes, ms: before.ms + Math.max(1, Date.now() - started) })
  try {
    while (!signal.aborted) {
      const { done, value } = await reader.read()
      if (done || signal.aborted) break
      bytes += value.length
      const now = Date.now()
      if (now - lastUpdate >= 250) {
        onProgress(tally())
        lastUpdate = now
      }
      if (before.ms + (now - started) >= TEST_MS) { cancel(); break }
    }
    if (!signal.aborted && bytes > 0) onProgress(tally())
    return tally()
  } finally {
    signal.removeEventListener("abort", cancel)
    reader.releaseLock()
  }
}

export function SpeedTestModal({ onClose }: { onClose: () => void }) {
  const [running, setRunning] = useState(true)
  const [runId, setRunId] = useState(0)
  const [mbps, setMbps] = useState<number | null>(null)
  const [stopped, setStopped] = useState(false)
  const [error, setError] = useState(false)
  const controllerRef = useRef<AbortController | null>(null)

  useEffect(() => {
    const controller = new AbortController()
    controllerRef.current = controller
    async function measure() {
      let tally: Tally = { bytes: 0, ms: 0 }
      // Also by the clock: on a fast link much of the time is between the downloads.
      const until = Date.now() + TEST_MS
      while (!controller.signal.aborted && tally.ms < TEST_MS && Date.now() < until) {
        tally = await measureOnce(controller.signal, tally, next => {
          if (!controller.signal.aborted) setMbps(mbpsOf(next))
        })
      }
    }
    void measure()
      .catch(() => { if (!controller.signal.aborted) setError(true) })
      .finally(() => { if (!controller.signal.aborted) setRunning(false) })
    return () => controller.abort()
  }, [runId])

  function startTest() {
    setRunning(true)
    setMbps(null)
    setStopped(false)
    setError(false)
    setRunId(value => value + 1)
  }
  function stopTest() {
    controllerRef.current?.abort()
    setStopped(true)
    setRunning(false)
  }

  return (
    <Modal
      title={
        <span className="flex items-center gap-2">
          <SpeedIcon className="h-4 w-4 text-blue-400" />
          <span>Speed test</span>
        </span>
      }
      onClose={() => {
        stopTest()
        onClose()
      }}
      size="sm"
      footer={
        <div className="flex justify-end">
          <button
            onClick={running ? stopTest : startTest}
            className="rounded-lg bg-blue-500/15 px-3 py-1.5 text-xs font-medium text-blue-400 hover:bg-blue-500/25"
          >
            {running ? "Stop" : "Run again"}
          </button>
        </div>
      }
    >
      <div className="flex flex-col items-center justify-center gap-3 py-6">
        {running && mbps === null ? (
          <>
            <ProgressActivityIcon className="h-8 w-8 animate-spin text-blue-400" />
            <p className="text-xs text-slate-500">Measuring throughput…</p>
          </>
        ) : mbps !== null ? (
          <>
            <p className="text-4xl font-bold text-blue-400">
              {mbps.toFixed(1)} <span className="text-base font-normal text-slate-500">Mbps</span>
            </p>
            <p role="status" className="text-center text-xs text-slate-400">
              {running ? "Measuring for about 10 seconds…" : error ? "The connection dropped during the test." : stopped ? "Stopped early." : speedMeaning(mbps)}
            </p>
            <p className="text-center text-xs text-slate-500">
              Between this device and the Pi. Not your internet or NAS speed.
            </p>
          </>
        ) : error ? (
          <p className="text-sm text-red-400">Speed test failed. Try again?</p>
        ) : (
          <p className="text-xs text-slate-500">Test stopped</p>
        )}
      </div>
    </Modal>
  )
}
