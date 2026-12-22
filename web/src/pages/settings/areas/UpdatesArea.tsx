import { useRef, useState, type ReactNode } from "react"
import { Link } from "react-router-dom"
import { ProgressActivityIcon } from "@/components/icons"
import { useAreaScope } from "@/components/settings/rows/rowContext"
import {
  AreaActions, Callout, RowButton, RowError, RowSwitch, SettingRow, SettingsBlock, SettingsGroup,
} from "@/components/settings/rows/SettingsRows"
import { LinkButton } from "@/components/settings/areas/system/parts"
import { InstallFromFile } from "@/components/settings/areas/updates/InstallFromFile"
import { UpdateSourceControl } from "@/components/settings/sections/UpdateSourceControl"
import { ReleaseNotes } from "@/components/settings/areas/updates/ReleaseNotes"
import { SystemPackages } from "@/components/settings/areas/updates/SystemPackages"
import { UpdateProgressModal } from "@/components/settings/areas/updates/UpdateProgressModal"
import { useUpdates, type ReleaseInfo, type Updates } from "@/components/settings/areas/updates/useUpdates"
import { api } from "@/lib/api"
import { InfoButton } from "@/components/ui/InfoButton"
import { formatRelativeTime } from "@/lib/drive-format"
import { usePref } from "@/lib/settings/configDraft"
import { cn } from "@/lib/utils"

function VersionChip({ version, developer }: { version: string | null; developer: boolean }) {
  return (
    <span className={cn("t-mono rounded-md px-[7px] py-0.5 text-[11px] font-medium",
      developer ? "bg-amber-400/15 text-amber-300" : "bg-white/[0.06] text-slate-300")}>
      {version ?? "…"}
    </span>
  )
}

function CheckButton({ updates, kind = "default" }: { updates: Updates; kind?: "default" | "primary" }) {
  return (
    <RowButton kind={kind} onClick={() => { void updates.check() }} disabled={updates.checking || updates.installing}>
      {updates.checking ? <><ProgressActivityIcon className="h-3.5 w-3.5 animate-spin" /> Checking</> : "Check for updates"}
    </RowButton>
  )
}

/** What an install was asked for, before it is confirmed. */
interface Asked {
  version: string
  /** What its button said. */
  action: string
  notes?: string
}

/** An update on offer: its version, the release notes and the button that asks to install it. */
function OfferRow({ label, hint, release, action, kind, updates, onAsk }: {
  label: string
  hint: string
  release: ReleaseInfo
  action: string
  kind: "solid" | "primary" | "default"
  updates: Updates
  onAsk: (asked: Asked) => void
}) {
  return (
    <SettingRow id="installed" label={`${label}: ${release.version}`} hint={hint}
      below={release.release_notes?.trim() ? <ReleaseNotes notes={release.release_notes} href={release.release_url} /> : undefined}>
      {release.release_url && !release.release_notes?.trim() && <LinkButton href={release.release_url}>Notes</LinkButton>}
      <RowButton kind={kind} disabled={updates.installing} onClick={() => onAsk({ version: release.version, action, notes: release.release_notes })}>{action}</RowButton>
    </SettingRow>
  )
}

function ThisVersion({ updates }: { updates: Updates }) {
  const { filter } = useAreaScope()
  const { version, developerBuild, installAgain, updateStatus, updateError, updateMessage, checkedAt, installFailed, stable, prerelease, revert, revertPrerelease } = updates
  const idle = updateStatus === "idle"
  const [asked, setAsked] = useState<Asked | null>(null)
  const [archiving, setArchiving] = useState(false)
  function ask(next: Asked) {
    setAsked(next)
    setArchiving(false)
    api.getDriveStatus().then((status) => setArchiving(status.archiving === true)).catch(() => { /* the warning covers it */ })
  }
  async function returnToOfficial() {
    const official = revert ?? (await updates.check())?.revert
    if (official) ask({ version: official.version, action: "Return to", notes: official.release_notes })
  }
  const note = developerBuild ? "developer build"
    : updateStatus === "done" ? updateMessage ?? undefined
      : updates.installing ? updateMessage ?? "Installing…"
        : checkedAt ? `Checked ${formatRelativeTime(checkedAt).replace(/^(Today|Yesterday)/, (day) => day.toLowerCase())}`
          : undefined
  const error = updateStatus === "error" ? updateError || "Update failed." : idle ? updateError : null
  return (
    <SettingsGroup title="This version">
      <SettingRow id="installed" label="Installed" hint={note} 
        below={error && (
          <div>
            <RowError>{error}</RowError>
            {installFailed && <Link to="/logs?tab=update" className="mt-1 inline-block text-xs text-blue-400 hover:text-blue-300">Open update log</Link>}
          </div>
        )}>
        <VersionChip version={version} developer={developerBuild} />
        {/* The area's heading holds this button; search results have no heading. */}
        {filter && <CheckButton updates={updates} />}
      </SettingRow>
      {developerBuild && (
        <SettingRow id="installed">
          <div className="flex flex-wrap justify-end gap-2">
            {revert?.release_url && <LinkButton href={revert.release_url}>Notes</LinkButton>}
            {/* The pre-release the build was made on is older than the build, so it is no update. */}
            {revertPrerelease && (
              <RowButton kind="solid" disabled={updates.installing || updates.checking}
                onClick={() => ask({ version: revertPrerelease.version, action: "Return to", notes: revertPrerelease.release_notes })}>
                Return to pre-release {revertPrerelease.version}
              </RowButton>
            )}
            <RowButton kind={revertPrerelease ? "default" : "solid"} disabled={updates.installing || updates.checking}
              onClick={() => { void returnToOfficial() }}>
              Return to official release
            </RowButton>
          </div>
        </SettingRow>
      )}
      {idle && installAgain && version && (developerBuild
        // No release holds a developer build, so there is nothing to download.
        ? <SettingRow id="installed" label={`Not finished: ${version}`}
            hint="Its startup steps could not be completed. Install its file again below." />
        : <OfferRow label="Not finished" hint="Its startup steps could not be completed. It is not installed again automatically."
            release={{ version, release_url: "", release_notes: "" }} action="Install again" kind="primary" updates={updates} onAsk={ask} />
      )}
      {idle && stable && (
        <OfferRow label="Stable" hint="Restarts the Pi; the car’s drive disconnects briefly." release={stable} action="Install" kind="solid" updates={updates} onAsk={ask} />
      )}
      {idle && prerelease && (
        <OfferRow label="Pre-release" hint="Test build — may contain bugs. Restarts the Pi." release={prerelease} action="Install" kind="default" updates={updates} onAsk={ask} />
      )}
      {idle && revert && !developerBuild && (
        <OfferRow label="Revert to Stable" hint="Downgrade from pre-release to latest stable. Restarts the Pi." release={revert} action="Revert" kind="primary" updates={updates} onAsk={ask} />
      )}
      {asked && !updates.installing && (
        <SettingRow id="installed">
          <Callout tone="amber" title={`${asked.action} ${asked.version}?`}>
            <p>
              The Pi restarts, and the car’s drive disconnects for a few minutes. Do this while parked, with Sentry Mode off.
              {archiving && " An archive is running and will be cut off."}
            </p>
            {asked.notes && <div className="mt-1"><ReleaseNotes notes={asked.notes} /></div>}
            <div className="mt-2 flex gap-2">
              <RowButton onClick={() => { setAsked(null); void updates.install(asked.version) }}>Install and restart</RowButton>
              <RowButton onClick={() => setAsked(null)}>Cancel</RowButton>
            </div>
          </Callout>
        </SettingRow>
      )}
    </SettingsGroup>
  )
}

/** A preference switch stored as two words ("enabled"/"disabled", "prerelease"/"stable"). */
function PrefSwitch({ settingKey, label, hint, on, off, isOn, info }: {
  settingKey: string
  label: string
  hint?: string
  on: string
  off: string
  isOn: (value: unknown) => boolean
  info: { title: string; body: ReactNode }
}) {
  const pref = usePref(settingKey)
  return (
    <SettingRow settingKey={settingKey} label={label} hint={hint}>
      <InfoButton title={info.title}>{info.body}</InfoButton>
      <RowSwitch label={label} checked={isOn(pref.value)} disabled={!pref.ready} onChange={(next) => { void pref.set(next ? on : off) }} />
    </SettingRow>
  )
}

/** The update-source picker; offers from the old source are re-checked when it changes. */
function UpdateSource({ updates }: { updates: Updates }) {
  const loaded = useRef<string | null>(null)
  return (
    <UpdateSourceControl onChange={(next) => {
      const previous = loaded.current
      loaded.current = next.repo
      if (previous !== null && previous !== next.repo) void updates.check()
    }} />
  )
}

export default function UpdatesArea() {
  const channel = usePref("update_channel")
  const updates = useUpdates({ includePrerelease: channel.value === "prerelease" })
  return (
    <>
      <AreaActions><CheckButton updates={updates} kind="primary" /></AreaActions>

      <ThisVersion updates={updates} />

      <SettingsGroup title="Automatic">
        <PrefSwitch settingKey="auto_install_stable_updates" label="Install stable updates automatically" hint="After archiving. Restarts the Pi."
          on="enabled" off="disabled" isOn={(value) => value === "enabled"}
          info={{
            title: "Automatic updates",
            body: <>
              <p>Installs newer stable releases after archiving new footage and finishing all follow-up work. Pre-releases are never installed automatically.</p>
              <ul className="list-disc space-y-2 pl-5">
                <li>The archive must still be reachable after downloading.</li>
                <li>With Tesla BLE paired, the car must report Park and Sentry Mode off. The Sentry Mode check is skipped when SentryUSB uses it for keep-awake.</li>
                <li>Without BLE pairing, only archive reachability is checked at this final step.</li>
              </ul>
              <p>If a required check fails or the car’s state is unknown, the update waits until the next successful archive with new footage.</p>
              <p>That includes test builds (vX.Y.Z-test.N) from a custom update source: install those by hand. A device on a test build moves to the next official stable release automatically once the source is Official again.</p>
              <p>Installation restarts the device and briefly disconnects the USB drive.</p>
            </>,
          }} />
        <PrefSwitch settingKey="auto_update_check" label="Check after archiving"
          on="enabled" off="disabled" isOn={(value) => value !== "disabled"}
          info={{
            title: "Update checks",
            body: <p>Checks GitHub releases after each archive cycle. This only checks availability; automatic installation is controlled separately.</p>,
          }} />
        <PrefSwitch settingKey="update_channel" label="Include pre-releases"
          on="prerelease" off="stable" isOn={(value) => value === "prerelease"}
          info={{
            title: "Pre-release updates",
            body: <p>Includes test builds when checking for updates. These builds may contain bugs. Automatic installation still uses stable releases only. A custom update source always includes them.</p>,
          }} />
      </SettingsGroup>

      <SettingsGroup title="Install from a file">
        <InstallFromFile updating={updates.installing} />
      </SettingsGroup>

      <SystemPackages />

      <SettingsGroup title="Update source">
        {/* Official, or a custom repository (owner or owner/name) whose
            releases are test builds; writes REPO in sentryusb.conf. */}
        <SettingsBlock id="update-source">
          <UpdateSource updates={updates} />
        </SettingsBlock>
      </SettingsGroup>

      <UpdateProgressModal updates={updates} />
    </>
  )
}
