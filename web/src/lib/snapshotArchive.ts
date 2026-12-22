/** How much of a snapshot's footage is verified (SHA-256) on the archive
 *  server. Absent when verification is off or there is no archive server. */
export interface ArchiveCoverage {
  state: "verified" | "pending" | "partial" | "failed" | "unverified" | "nothing"
  clips: number
  verified: number
  verified_twice: number
  /** Of verified: re-encoded in place by Sentry Manager (checked by codec, not checksum). */
  converted?: number
  /** Of verified: matched by the SMB/NFS quick check rather than a full checksum. */
  quick?: number
  /** Of verified: matched by the basic check (size and frames) rather than a checksum. */
  basic?: number
  /** Re-encoded by Sentry Manager before anything confirmed the original. */
  unconfirmed?: number
  pending: number
  failed: number
  not_archived: number
  ready_to_delete: boolean
  last_checked_unix: number | null
}

const clips = (n: number) => `${n.toLocaleString()} ${n === 1 ? "clip" : "clips"}`

/** Everything a snapshot's tag stands for, one short line each. */
export function archiveDetails(a: ArchiveCoverage, formatDate: (unix: number) => string): string[] {
  const lines: string[] = []
  if (a.state === "verified") {
    lines.push(`All ${clips(a.clips)} were sent to the archive server and ${a.basic === a.clips ? "match the Pi's copy by size and frames (basic check)" : "their SHA-256 checksums match the Pi's copy"}.`)
    if (a.basic && a.basic < a.clips) lines.push(`${a.basic} of them were checked by size and frames (basic check) instead of SHA-256.`)
    if (a.quick) lines.push(`${a.quick} were checked with the quick check (size, frame index and spot checks of the video) instead of reading them back whole.`)
    if (a.converted) lines.push(`${a.converted} of them were re-encoded by Sentry Manager (H.265/AV1); their originals were confirmed by checksum before or during conversion.`)
    lines.push(a.verified_twice === a.clips ? "Every clip has been checked twice." : `Checked twice so far: ${a.verified_twice.toLocaleString()} of ${clips(a.clips)}.`)
  } else {
    lines.push(a.verified > 0
      ? `Verified on the archive server: ${a.verified.toLocaleString()} of ${clips(a.clips)}.`
      : `None of this snapshot's ${clips(a.clips)} are verified on the archive server yet.`)
    if (a.pending > 0) lines.push(`Waiting to be checked: ${clips(a.pending)}. Snapshots share most of their clips, so several move forward together.`)
    if (a.failed > 0) lines.push(`Didn't match the Pi's copy, or missing on the server: ${clips(a.failed)}. Sent again on the next archive.`)
    if (a.unconfirmed) lines.push(`Unconfirmed: ${clips(a.unconfirmed)}. Sentry Manager re-encoded them before their original could be checked, so this snapshot is never deleted automatically.`)
    if (a.not_archived > 0) lines.push(`In a folder this device doesn't archive: ${clips(a.not_archived)}. This snapshot is never deleted automatically.`)
  }
  if (a.last_checked_unix) lines.push(`Last checked ${formatDate(a.last_checked_unix)}.`)
  if (a.ready_to_delete) lines.push(READY_TO_DELETE)
  return lines
}

export const READY_TO_DELETE = "Auto-delete is on and every clip is verified twice, so this snapshot is deleted at the next archive cycle."

/** Why a snapshot is stuck or kept, short enough to show without a tap. */
export function archiveReason(a: ArchiveCoverage | null | undefined): string | null {
  if (!a) return null
  if (a.state === "failed") return `${clips(a.failed)} will be sent again on the next archive.`
  if (a.state !== "partial" && a.state !== "unverified") return null
  if (a.not_archived > 0) return `${clips(a.not_archived)} ${a.not_archived === 1 ? "is" : "are"} in a folder that isn't archived, so auto-delete skips this one.`
  if (a.unconfirmed) return `${clips(a.unconfirmed)} couldn't be confirmed, so auto-delete skips this one.`
  const missing = a.clips - a.verified - a.pending - a.failed
  if (missing > 0) return `${clips(missing)} ${missing === 1 ? "isn't" : "aren't"} confirmed on the archive server yet.`
  return null
}
