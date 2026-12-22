export interface ProcessResult { text: string; failed: boolean }

/** What a finished job found, from the event the Pi sends when it ends. */
export function processResultText(msg: { status: string; processed?: number; routes_found?: number; errorCount?: number; errors?: string[]; error?: string }): ProcessResult {
  if (msg.status === "error") return { text: msg.error ? `Processing failed: ${msg.error}` : "Processing failed.", failed: true }
  const errors = msg.errorCount ?? 0
  if (errors > 0) return { text: `Finished with ${errors.toLocaleString()} ${errors === 1 ? "error" : "errors"}.${msg.errors?.[0] ? ` First: ${msg.errors[0]}.` : ""}`, failed: true }
  if (msg.processed === undefined) return { text: "Processing finished.", failed: false }
  if (msg.processed === 0) return { text: "Nothing new to process.", failed: false }
  return { text: `Done: ${msg.processed.toLocaleString()} ${msg.processed === 1 ? "clip" : "clips"} read.`, failed: false }
}

/** "120 of 900 clips, about 15 min left" */
export function processProgressText(current: number, total: number, etaSeconds?: number | null): string {
  const count = `${current.toLocaleString()} of ${total.toLocaleString()} clips`
  if (etaSeconds == null || !Number.isFinite(etaSeconds)) return count
  if (etaSeconds < 60) return `${count}, less than a minute left`
  if (etaSeconds < 3600) return `${count}, about ${Math.round(etaSeconds / 60)} min left`
  return `${count}, about ${(etaSeconds / 3600).toFixed(1)} h left`
}
