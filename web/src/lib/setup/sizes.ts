// Drive sizes as setup reads them (crates/setup/src/disk_images.rs
// dehumanize, setup/pi/create-backingfiles.sh): T, G or M with an optional
// B, in any case, powers of two (1T = 1024G), decimals allowed. A bare
// number is GB here: buildConfigBody saves it with a G.

/** K is never offered, but a hand-edited "1024K" keeps its unit. */
export type SizeUnit = "T" | "G" | "M" | "K"

export const SIZE_UNIT_OPTIONS: { value: SizeUnit; label: string }[] = [
  { value: "T", label: "TB" },
  { value: "G", label: "GB" },
  { value: "M", label: "MB" },
]

export const SIZE_UNIT_LABELS: Record<SizeUnit, string> = { T: "TB", G: "GB", M: "MB", K: "KB" }

/** The unit menu's options: TB, GB, MB, and KB only while a size is in KB. */
export function sizeUnitOptions(current: SizeUnit): { value: SizeUnit; label: string }[] {
  return current === "K" ? [...SIZE_UNIT_OPTIONS, { value: "K", label: "KB" }] : SIZE_UNIT_OPTIONS
}

/** The largest drive image: an MBR partition table can't reach 2 TiB. */
export const MAX_IMAGE_GIB = 2048 - 1 / 1024

// As setup reads it: no space before the unit, and a B only after one.
const SIZE = /^(\d+(?:\.\d*)?|\.\d+)(?:([TGMK])B?)?$/

/** GiB of a size string; 0 when empty, NaN when it isn't a size. */
export function parseSizeGiB(raw: string | undefined): number {
  const text = (raw ?? "").trim().toUpperCase()
  if (!text) return 0
  const match = SIZE.exec(text)
  if (!match) return NaN
  const scale = { T: 1024, G: 1, "": 1, M: 1 / 1024, K: 1 / (1024 * 1024) }[(match[2] ?? "") as "T" | "G" | "" | "M" | "K"]
  return parseFloat(match[1]) * scale
}

/** The unit a size string is written in, or undefined when it names none. */
export function sizeUnitOf(raw: string): SizeUnit | undefined {
  if (/[tT][bB]?$/.test(raw)) return "T"
  if (/[mM][bB]?$/.test(raw)) return "M"
  if (/[gG][bB]?$/.test(raw)) return "G"
  if (/[kK][bB]?$/.test(raw)) return "K"
  return undefined
}

/** The number of a size string, without its unit ("1.5T" → "1.5"). */
export function sizeNumber(raw: string): string {
  return raw.trim().replace(/\s*[tTgGmMkK]?[bB]?$/, "")
}

/** What a size field keeps of typed text: digits and one decimal point. */
export function cleanSizeInput(typed: string): string {
  const kept = typed.replace(/[^0-9.]/g, "")
  const dot = kept.indexOf(".")
  return dot < 0 ? kept : kept.slice(0, dot + 1) + kept.slice(dot + 1).replace(/\./g, "")
}

/** The number a size field commits: a trailing point dropped, "" for none. */
export function committedNumber(typed: string): string {
  const cleaned = cleanSizeInput(typed).replace(/\.$/, "")
  return /\d/.test(cleaned) ? cleaned : ""
}

/** A size for a message, with its unit: "40G", "1.5T", "0G" for none. */
export function formatSize(raw: string | undefined): string {
  const text = (raw ?? "").trim()
  if (!text) return "0G"
  const number = sizeNumber(text) || "0"
  return number + (sizeUnitOf(text) ?? "G")
}

/** Whether two size strings are the same size ("1T" and "1024G", "40" and "40G"). */
export function sameSize(a: string | undefined, b: string | undefined): boolean {
  const left = parseSizeGiB(a)
  const right = parseSizeGiB(b)
  if (Number.isFinite(left) && Number.isFinite(right)) return Math.abs(left - right) < 1 / (1024 * 1024)
  return (a ?? "").trim().toUpperCase() === (b ?? "").trim().toUpperCase()
}
