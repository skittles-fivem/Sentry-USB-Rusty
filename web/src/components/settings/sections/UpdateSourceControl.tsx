import { useEffect, useState } from "react"
import { InfoButton } from "@/components/ui/InfoButton"
import { RowSegmented } from "@/components/settings/rows/RowControls"
import { RowButton, RowError } from "@/components/settings/rows/SettingsRows"
import { rowInputClass } from "@/components/settings/rows/rowInputClass"
import { DEFAULT_TEST_REPO, OFFICIAL_REPO, isValidRepo, type UpdateSource } from "./updateSource"

export function UpdateSourceControl({ onChange }: { onChange?: (source: UpdateSource) => void }) {
  const [source, setSource] = useState<UpdateSource | null>(null)
  const [custom, setCustom] = useState(false)
  const [repo, setRepo] = useState(DEFAULT_TEST_REPO)
  const [saving, setSaving] = useState(false)
  const [error, setError] = useState<string | null>(null)

  function apply(next: UpdateSource) {
    if (typeof next?.repo !== "string" || typeof next.official !== "boolean") throw new Error("Could not read the update source.")
    setSource(next)
    setCustom(!next.official)
    if (!next.official) setRepo(next.repo)
    onChange?.(next)
  }

  useEffect(() => {
    let active = true
    fetch("/api/system/update-source")
      .then(async response => {
        if (!response.ok) throw new Error()
        return response.json()
      })
      .then(data => { if (active) apply(data) })
      .catch(() => { if (active) setError("Could not load the update source. Reload to try again.") })
    return () => { active = false }
  // eslint-disable-next-line react-hooks/exhaustive-deps -- load once on mount
  }, [])

  async function save(nextRepo: string) {
    setSaving(true)
    setError(null)
    try {
      const response = await fetch("/api/system/update-source", {
        method: "PUT", headers: { "Content-Type": "application/json" }, body: JSON.stringify({ repo: nextRepo }),
      })
      const data = await response.json().catch(() => ({}))
      if (!response.ok) throw new Error(data.error || "Could not save the update source. Try again.")
      apply(data)
    } catch (e) { setError(e instanceof Error ? e.message : "Could not save the update source. Try again.") }
    finally { setSaving(false) }
  }

  const trimmed = repo.trim()
  const valid = isValidRepo(trimmed)
  const unchanged = source !== null && !source.official && source.repo === trimmed
  const disabled = source === null || saving

  return <div className="flex flex-col gap-2.5 px-3.5 py-2.5">
    <div className="flex flex-wrap items-center gap-x-3.5 gap-y-2">
      <div className="min-w-[120px] flex-1">
        <span className="t-md font-medium">Download updates from</span>
        <InfoButton title="Update source">
          <p>Where updates are downloaded from. Official releases come from {source?.official_repo ?? OFFICIAL_REPO}.</p>
          <p>A custom repository is for testing a fork's builds. Tag them <code>v&lt;next patch&gt;-test.&lt;n&gt;</code> (for example v3.28.10-test.1 while official is v3.28.9), so the next official release always counts as newer. Switch back to Official to get that release in one update.</p>
          <p>Test builds are pre-releases, so they are never installed automatically. Install them with the button above.</p>
        </InfoButton>
        <span className="t-xs mt-px block text-[11.5px]">
          {source && !source.official
            ? <span className="text-amber-300">Updates from {source.repo} (test builds)</span>
            : <>Official releases from {source?.official_repo ?? OFFICIAL_REPO}</>}
        </span>
      </div>
      <RowSegmented<"official" | "custom">
        label="Update source"
        disabled={disabled}
        value={custom ? "custom" : "official"}
        options={[{ value: "official", label: "Official" }, { value: "custom", label: "Custom repository" }]}
        onChange={(next) => {
          if (next === "custom") setCustom(true)
          else { setCustom(false); if (source && !source.official) void save("") }
        }}
      />
    </div>
    {custom && <div className="flex items-center gap-2">
      <input type="text" aria-label="Custom update repository" value={repo} spellCheck={false} disabled={disabled}
        onChange={e => setRepo(e.target.value)} placeholder={DEFAULT_TEST_REPO}
        className={rowInputClass({ width: "full", bad: !valid, className: "min-w-0 flex-1 font-mono" })} />
      <RowButton kind="primary" disabled={disabled || !valid || unchanged} onClick={() => void save(trimmed)}>
        {saving ? "Saving…" : "Save"}
      </RowButton>
    </div>}
    {custom && !valid && <RowError>Enter owner/name, for example {DEFAULT_TEST_REPO}.</RowError>}
    {error && <RowError>{error}</RowError>}
  </div>
}
