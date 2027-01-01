import { SettingRow } from "@/components/settings/rows/SettingsRows"
import { SelectMenu } from "@/components/ui/SelectMenu"
import { useSetting } from "@/lib/settings/configDraft"

const KEY = "ARCHIVE_PARALLEL_CLIPS"
const COUNTS = [1, 2, 3, 4, 6, 8, 10, 12, 16, 20, 24]

/** The menu's value for a saved one, read as run/cifs_archive/archive-parallel.sh does. */
function chosen(saved: string): string {
  const value = saved.trim()
  if (["no", "false", "off", "0"].includes(value)) return "1"
  return /^([1-9]|1[0-9]|2[0-4])$/.test(value) ? value : "auto"
}

/** How many clips an SMB archive copies at the same time. */
export function ArchiveParallelRow() {
  const setting = useSetting(KEY)
  const value = chosen(setting.value)
  // A number written into the config by hand stays in the list.
  const counts = value === "auto" || COUNTS.includes(Number(value)) ? COUNTS : [...COUNTS, Number(value)].sort((a, b) => a - b)
  return (
    <SettingRow settingKey={KEY} label="Clips uploaded at once"
      hint="Automatic finds the fastest number, up to 24. Clips on the SD card: 2 at most. Counts from the next archive.">
      <SelectMenu size="row" label="Clips uploaded at once" value={value} disabled={!setting.ready} onChange={setting.set}
        options={[{ value: "auto", label: "Automatic" }, ...counts.map((n) => ({ value: String(n), label: String(n) }))]} />
    </SettingRow>
  )
}
