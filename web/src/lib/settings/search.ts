import { AREA_NAMES, type AreaId } from "./areas"

/**
 * One searchable row of an area. Each area lists its rows in a small data
 * file (`pages/settings/areas/<id>.rows.ts`) that the page loads up front;
 * the area itself, with its controls, is only loaded when it is opened or
 * has a match.
 */
export interface SearchRow {
  /** Unique within the area: the `id` its `<SettingRow>` carries. */
  id: string
  label: string
  hint?: string
  /** The title of the group the row sits in. */
  group?: string
  /** Other words to find it by, never shown. */
  keywords?: string
}

export interface AreaRows {
  area: AreaId
  rows: SearchRow[]
}

export interface AreaMatches {
  area: AreaId
  /** The matching rows' ids, in the area's order. */
  ids: string[]
}

/** The query as it is matched: trimmed, case ignored. */
export function normalizeQuery(query: string): string {
  return query.trim().toLowerCase()
}

function words(query: string): string[] {
  return normalizeQuery(query).split(/\s+/).filter(Boolean)
}

/**
 * The rows a query finds, by area, in the page's order: each of its words,
 * in any order, is looked for in the row's label, hint, group and keywords,
 * or, when none of an area's rows match, in the area's name (which then
 * finds all of them).
 */
export function searchRows(areas: AreaRows[], query: string): AreaMatches[] {
  const needles = words(query)
  if (!needles.length) return []
  const inText = (text: string) => needles.every((needle) => text.toLowerCase().includes(needle))
  const matches: AreaMatches[] = []
  for (const { area, rows } of areas) {
    let ids = rows
      .filter((row) => inText([row.label, row.hint, row.group, row.keywords].filter(Boolean).join(" ")))
      .map((row) => row.id)
    // The area's name alone ("archive" in "Footage & Archive") would match
    // every row in it; it counts only when nothing in the area matches.
    if (!ids.length && inText(AREA_NAMES[area])) ids = rows.map((row) => row.id)
    if (ids.length) matches.push({ area, ids })
  }
  return matches
}

/** A page outside Settings that people look for here. */
export interface PageLink { label: string; to: string; keywords: string }

const PAGES: PageLink[] = [
  { label: "Logs", to: "/logs", keywords: "log archiveloop error history" },
  { label: "Diagnostics", to: "/logs?tab=diagnostics", keywords: "log debug report bluetooth" },
  { label: "Terminal", to: "/terminal", keywords: "ssh shell console command line" },
  { label: "Snapshots", to: "/snapshots", keywords: "snapshot archive verify clips delete" },
  { label: "Schedules", to: "/schedules", keywords: "schedule charge charging precondition battery heat warm-up winter" },
  { label: "Notifications", to: "/notifications", keywords: "notification history alerts" },
]

/** The pages a query finds, by the same rule as the rows. */
export function searchPages(query: string): PageLink[] {
  const needles = words(query)
  if (!needles.length) return []
  return PAGES.filter((page) => needles.every((needle) => `${page.label} ${page.keywords}`.toLowerCase().includes(needle)))
}

/** `text` cut around the first place the query, or else one of its words, appears, to mark it. */
export function highlightParts(text: string, query: string): { text: string; match: boolean }[] {
  const lower = text.toLowerCase()
  const needle = [normalizeQuery(query), ...words(query)].find((part) => part && lower.includes(part)) ?? ""
  const at = needle ? lower.indexOf(needle) : -1
  if (at < 0) return [{ text, match: false }]
  return [
    { text: text.slice(0, at), match: false },
    { text: text.slice(at, at + needle.length), match: true },
    { text: text.slice(at + needle.length), match: false },
  ].filter((part) => part.text !== "")
}
