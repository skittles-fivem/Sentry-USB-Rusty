import { lazy, Suspense, useState } from "react"
import { ProgressActivityIcon } from "@/components/icons"
import { RowButton, RowError } from "@/components/settings/rows/SettingsRows"
import { configDraft } from "@/lib/settings/configDraft"
import type { RawConfigEntry } from "@/lib/settings/rawConfig"

// Only mounted while open, so its bundle waits until then.
const RawConfigEditor = lazy(() => import("@/components/settings/sections/RawConfigEditor").then(m => ({ default: m.RawConfigEditor })))

/** Opens the key-by-key editor for sentryusb.conf. */
export function ConfigEditorButton() {
  const [rawConfig, setRawConfig] = useState<Record<string, RawConfigEntry> | null>(null)

  const [opening, setOpening] = useState(false)
  const [failed, setFailed] = useState(false)

  async function open() {
    setOpening(true)
    setFailed(false)
    try {
      // Never from the browser cache: edits are found by comparing with it.
      const response = await fetch("/api/setup/config", { cache: "no-store" })
      if (!response.ok) throw new Error()
      setRawConfig(await response.json())
    } catch {
      setFailed(true)
    }
    setOpening(false)
  }

  return (
    <>
      {failed && <RowError>Couldn’t read the configuration. Try again.</RowError>}
      <RowButton disabled={opening} onClick={() => { void open() }}>
        {opening ? <><ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Opening…</> : "Open editor"}
      </RowButton>
      {rawConfig && (
        <Suspense fallback={null}>
          <RawConfigEditor config={rawConfig} onClose={() => {
            setRawConfig(null)
            // Another page may have saved meanwhile: read it again.
            void configDraft.load()
          }} />
        </Suspense>
      )}
    </>
  )
}
