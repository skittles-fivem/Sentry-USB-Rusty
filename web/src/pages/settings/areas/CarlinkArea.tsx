import { useCallback, useEffect, useState } from "react"
import { Link } from "react-router-dom"
import { CarCodesCard } from "@/components/settings/areas/carlink/CarCodesCard"
import { ControlCard } from "@/components/settings/areas/carlink/ControlCard"
import { PairingCard, ResetCard } from "@/components/settings/areas/carlink/PairingCard"
import { PiLogCard } from "@/components/settings/areas/carlink/PiLogCard"
import { TrustStatement } from "@/components/settings/areas/carlink/TrustStatement"
import { CarlinkError, carlink, parseView, type View } from "@/components/settings/areas/carlink/api"
import { Callout, SettingRow, SettingsBlock, SettingsGroup } from "@/components/settings/rows/SettingsRows"
import { settingsHref } from "@/lib/settings/areas"

/** How often the open page reads the state again. */
const POLL_MS = 5000

type Blocked = { kind: "login" } | { kind: "error"; message: string }

/**
 * Settings > Sentry Mate control (design P2.10). It does not use the config
 * draft: each control calls its own route and shows the state it answers.
 * Nothing here is reachable from Sentry Mate.
 */
export default function CarlinkArea() {
  const [view, setView] = useState<View | null>(null)
  const [blocked, setBlocked] = useState<Blocked | null>(null)
  const [now, setNow] = useState(() => Date.now())

  const show = useCallback((next: View) => {
    setView(next)
    setBlocked(null)
    setNow(Date.now())
  }, [])

  useEffect(() => {
    let current = true
    const load = () => {
      carlink("GET", "", parseView)
        .then((next) => { if (current) show(next) })
        .catch((err: unknown) => {
          if (!current) return
          if (err instanceof CarlinkError && err.code === "login_required") setBlocked({ kind: "login" })
          else setBlocked({ kind: "error", message: err instanceof Error ? err.message : String(err) })
        })
    }
    load()
    const timer = setInterval(load, POLL_MS)
    return () => {
      current = false
      clearInterval(timer)
    }
  }, [show])

  if (blocked?.kind === "login") {
    return (
      <SettingsGroup title="Sentry Mate control">
        <SettingRow id="carlink-pairing">
          <Callout tone="amber" title="Web login needed">
            Set a web login first (Security & Privacy). Sentry Mate control can only be set up by someone signed in to this
            Sentry USB.{" "}
            <Link className="text-blue-400 hover:underline" to={settingsHref({ area: "security", row: "WEB_USERNAME" })}>
              Security & Privacy
            </Link>
          </Callout>
        </SettingRow>
      </SettingsGroup>
    )
  }

  if (!view) {
    if (!blocked) return null
    return (
      <SettingsGroup title="Sentry Mate control">
        <SettingRow id="carlink-pairing"><Callout tone="red">{blocked.message}</Callout></SettingRow>
      </SettingsGroup>
    )
  }

  return (
    <>
      <SettingsGroup title="What Sentry Mate control can do">
        <SettingsBlock id="carlink-trust">
          <div className="px-3.5 py-3"><TrustStatement /></div>
        </SettingsBlock>
      </SettingsGroup>
      {blocked && (
        <SettingsGroup title="Sentry Mate control">
          <SettingRow id="carlink-pairing"><Callout tone="red">{blocked.message}</Callout></SettingRow>
        </SettingsGroup>
      )}
      {view.state === "failed" ? (
        <ResetCard error={view.error} onView={show} />
      ) : (
        <>
          <PairingCard view={view} now={now} onView={show} />
          {view.paired && <ControlCard view={view} onView={show} />}
          <CarCodesCard view={view} now={now} onView={show} />
        </>
      )}
      <PiLogCard headN={view.log.head_n} />
    </>
  )
}
