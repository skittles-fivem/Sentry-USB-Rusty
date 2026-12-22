import { useCallback, useEffect, useState } from "react"
import { applySetup, preflightSetup } from "@/lib/setup/apply"
import { buildConfigBody } from "@/lib/setup/requestBody"
import { useSetupMonitor } from "@/lib/setup/useSetupMonitor"
import { configDraft } from "@/lib/settings/configDraft"
import type { DestructiveChange } from "@/lib/setup/destructive"

const UNREADABLE = "Couldn't load settings."

/**
 * Reviewing and applying the staged changes: the checks before the review
 * dialog opens, the dialog's actions, and the setup run that follows.
 */
export function useApplyFlow() {
  const monitor = useSetupMonitor()
  const { markApplying, markRunning, reset } = monitor
  const [open, setOpen] = useState(false)
  /** Reading the Pi, asking it about free space, or saving. */
  const [busy, setBusy] = useState(false)
  /** The Pi's free-space rejection for the draft as it stands. */
  const [spaceRejection, setSpaceRejection] = useState<string | null>(null)
  /** What the Pi says the draft would erase; null when it could not be asked. */
  const [erases, setErases] = useState<DestructiveChange[] | null>(null)
  const [error, setError] = useState<string | null>(null)
  /** Saved changes are waiting for the Pi's next restart. */
  const [restartPending, setRestartPending] = useState(false)
  /** Why the last run did not apply them. */
  const [pendingProblem, setPendingProblem] = useState<string | null>(null)

  useEffect(() => {
    let cancelled = false
    fetch("/api/setup/status", { cache: "no-store" })
      .then((response) => (response.ok ? response.json() : null))
      .then((status) => {
        if (cancelled || status?.setup_running) return
        const problem = status?.setup_finished ? status.error?.message || null : null
        setPendingProblem(problem)
        if (problem || status?.apply_on_restart === true) setRestartPending(true)
      })
      .catch(() => {})
    return () => { cancelled = true }
  }, [])

  /**
   * Brings the draft up to date with the Pi, then asks it whether the
   * drive sizes fit. False when the Pi could not be read.
   */
  const check = useCallback(async (): Promise<boolean> => {
    setBusy(true)
    setError(null)
    try {
      if (!await configDraft.load()) {
        setError(UNREADABLE)
        return false
      }
      const { errors } = configDraft.review()
      const found = errors.length ? null : await preflightSetup(buildConfigBody(configDraft.getState().draft))
      setSpaceRejection(found?.rejection ?? null)
      setErases(found?.erases ?? null)
      return true
    } finally {
      setBusy(false)
    }
  }, [])

  /** "Review & apply". The dialog opens once the checks are back. */
  const review = useCallback(async () => {
    if (await check()) setOpen(true)
  }, [check])

  /** The Pi would erase something that was not confirmed: ask in the dialog. */
  const askToErase = useCallback((changes: DestructiveChange[]) => {
    setSpaceRejection(null)
    setErases(changes)
    setOpen(true)
  }, [])

  const close = useCallback(() => {
    setOpen(false)
    setErases(null)
    setError(null)
  }, [])

  /** "Skip Data-Affecting Changes": un-stage them, then review what is left. */
  const skipDestructive = useCallback(async () => {
    configDraft.skipDestructive(erases)
    if (configDraft.pending().length === 0) {
      close()
      return
    }
    await check()
  }, [check, close, erases])

  const run = useCallback(async () => {
    setBusy(true)
    setError(null)
    try {
      // What is sent is the whole config, so it is read once more first.
      if (!await configDraft.load()) {
        setError(UNREADABLE)
        return
      }
      // A setting saved elsewhere since the review may have made it invalid.
      if (configDraft.review().errors.length) return
      // The dialog listed these when "Delete Data & Apply All" was pressed.
      const confirmed = (erases ?? []).flatMap((change) => change.id ?? [])
      const outcome = await applySetup(configDraft.getState().draft, markApplying, "now", confirmed)
      if (outcome.status === "started") {
        markRunning()
        configDraft.markApplied()
        setRestartPending(false)
        setOpen(false)
        setSpaceRejection(null)
        setErases(null)
        return
      }
      reset()
      if (outcome.status === "confirm") askToErase(outcome.changes)
      else if (outcome.status === "space") setSpaceRejection(outcome.message)
      else if (outcome.status === "error") setError(outcome.message)
    } finally {
      setBusy(false)
    }
  }, [askToErase, erases, markApplying, markRunning, reset])

  /** "Apply at next restart": saved now, applied when the Pi next starts. */
  const applyLater = useCallback(async () => {
    setBusy(true)
    setError(null)
    try {
      if (!await configDraft.load()) {
        setError(UNREADABLE)
        return
      }
      if (configDraft.review().errors.length) return
      const outcome = await applySetup(configDraft.getState().draft, undefined, "restart")
      if (outcome.status === "pending") {
        configDraft.markApplied()
        setRestartPending(true)
        setPendingProblem(null)
        setOpen(false)
        setSpaceRejection(null)
        return
      }
      if (outcome.status === "confirm") askToErase(outcome.changes)
      else if (outcome.status === "space") setSpaceRejection(outcome.message)
      else if (outcome.status === "error") setError(outcome.message)
    } finally {
      setBusy(false)
    }
  }, [askToErase])

  /** After a failed run: start it again. The config is already on the Pi. */
  const retry = useCallback(async () => {
    setBusy(true)
    setError(null)
    try {
      const outcome = await applySetup(configDraft.getState().draft, markApplying)
      if (outcome.status === "started") {
        markRunning()
        return
      }
      reset()
      if (outcome.status === "confirm") askToErase(outcome.changes)
      else if (outcome.status !== "pending") setError(outcome.message)
    } finally {
      setBusy(false)
    }
  }, [askToErase, markApplying, markRunning, reset])

  /**
   * Starts a setup run with nothing staged, for settings that are already
   * on the Pi but not applied (after a config restore). Anything staged is
   * applied with it, as the whole draft is sent. The dialog opens first
   * when a drive would be erased.
   */
  const runNow = useCallback(async () => {
    setBusy(true)
    setError(null)
    try {
      if (!await configDraft.load()) {
        setError(UNREADABLE)
        return
      }
      const { errors, destructive } = configDraft.review()
      if (errors.length || destructive.length) {
        // Something staged cannot be applied as it stands, or may erase a
        // drive: the review says what.
        if (await check()) setOpen(true)
        return
      }
      const outcome = await applySetup(configDraft.getState().draft, markApplying)
      if (outcome.status === "started") {
        markRunning()
        configDraft.markApplied()
        setRestartPending(false)
        return
      }
      reset()
      if (outcome.status === "confirm") askToErase(outcome.changes)
      else if (outcome.status !== "pending") setError(outcome.message)
    } finally {
      setBusy(false)
    }
  }, [askToErase, check, markApplying, markRunning, reset])

  /** The run is over (or was sent back): the Pi's settings are read again. */
  const finish = useCallback(() => {
    reset()
    void configDraft.load()
  }, [reset])

  const dismissError = useCallback(() => setError(null), [])

  return {
    open, busy, spaceRejection, erases, error, restartPending, pendingProblem,
    review, close, skipDestructive, apply: run, applyLater, runNow, retry, finish, dismissError,
    phase: monitor.phase, setupMessage: monitor.setupMessage, deviceIp: monitor.deviceIp,
  }
}
