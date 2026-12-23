import type { ReactNode } from "react"
import { RowSwitch, SettingRow } from "@/components/settings/rows/SettingsRows"
import { InfoButton } from "@/components/ui/InfoButton"
import { usePref } from "@/lib/settings/configDraft"

/** A preference switch stored as two words ("enabled"/"disabled", "prerelease"/"stable"). */
export function PrefSwitch({ settingKey, label, hint, on, off, isOn, info, below }: {
  settingKey: string
  label: string
  hint?: string
  on: string
  off: string
  isOn: (value: unknown) => boolean
  info: { title: string; body: ReactNode }
  below?: ReactNode
}) {
  const pref = usePref(settingKey)
  return (
    <SettingRow settingKey={settingKey} label={label} hint={hint} below={below}>
      <InfoButton title={info.title}>{info.body}</InfoButton>
      <RowSwitch label={label} checked={isOn(pref.value)} disabled={!pref.ready} onChange={(next) => { void pref.set(next ? on : off) }} />
    </SettingRow>
  )
}
