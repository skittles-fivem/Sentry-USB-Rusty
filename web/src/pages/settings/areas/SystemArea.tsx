import { Link } from "react-router-dom"
import { DeviceModals } from "@/components/settings/areas/system/DeviceModals"
import { WifiFirmwareOfferSection } from "@/components/settings/sections/WifiFirmwareOfferSection"
import { BackupRestore } from "@/components/settings/areas/system/BackupRestore"
import { ClockBattery } from "@/components/settings/areas/system/ClockBattery"
import { ConfigEditorButton } from "@/components/settings/areas/system/ConfigEditorButton"
import { LinkButton } from "@/components/settings/areas/system/parts"
import { RowInput } from "@/components/settings/rows/RowControls"
import { PiFacts } from "@/components/settings/areas/system/PiFacts"
import { TemperatureInput } from "@/components/settings/areas/system/TemperatureInput"
import { useDeviceTools, type DeviceTools } from "@/components/settings/areas/system/useDeviceTools"
import {
  AdvancedGroup, AreaActions, RowButton, RowError, RowSwitch, SettingRow, SettingsBlock, SettingsGroup,
} from "@/components/settings/rows/SettingsRows"
import { useAreaScope } from "@/components/settings/rows/rowContext"
import { useSetting, useTypedSetting } from "@/lib/settings/configDraft"
import { settingsHref } from "@/lib/settings/areas"
import { useDrives } from "@/lib/storage/usbDrive"
import { useUnits } from "@/lib/units"
import { useSettingsShell } from "../shellContext"

function RestartButton({ tools }: { tools: DeviceTools }) {
  return (
    <RowButton kind="danger" disabled={tools.restarting} onClick={() => { void tools.restart() }}>{tools.restartLabel}</RowButton>
  )
}

/** A staged text setting with a plain box. */
function TextSetting({ settingKey, label, placeholder, small, suffix }: {
  settingKey: string
  label: string
  placeholder?: string
  small?: boolean
  suffix?: string
}) {
  const setting = useTypedSetting(settingKey)
  return (
    <SettingRow settingKey={settingKey} label={label}>
      <RowInput aria-label={label} small={small} suffix={suffix} placeholder={placeholder} value={setting.value}
        disabled={!setting.ready} {...setting.inputProps} />
    </SettingRow>
  )
}

export default function SystemArea() {
  const { status, refreshStatus, version, hostname, runSetup, setupBusy } = useSettingsShell()
  const { filter } = useAreaScope()
  const tools = useDeviceTools(status, refreshStatus)
  const { drives } = useDrives()
  const { systemTempF } = useUnits()
  const postArchive = useSetting("TEMPERATURE_POSTARCHIVE")
  const systemUnit = useSetting("SYSTEM_TEMPERATURE_UNIT")
  const tempUnit = useSetting("TEMPERATURE_UNIT")
  // The wizard's rule: the thresholds are typed in the Pi-temperature unit.
  const fahrenheit = (systemUnit.value || tempUnit.value) === "F"
  const isPi5 = !!status?.sbc_model?.includes("Raspberry Pi 5")
  const postArchiveOn = (postArchive.value || "true") === "true"

  return (
    <>
      <AreaActions>
        <RowButton onClick={tools.openHealth}>Health check</RowButton>
        <RestartButton tools={tools} />
        {tools.restartNote && <p role="status" className="w-full text-[11.5px] text-amber-300">{tools.restartNote}</p>}
      </AreaActions>

      <SettingsGroup title="This Pi">
        <SettingRow id="this-pi">
          <PiFacts status={status} hostname={hostname} version={version} systemTempF={systemTempF} />
        </SettingRow>
        <SettingRow id="pi-tools" below={tools.error ? <RowError>{tools.error}</RowError>
          : filter && tools.restartNote ? <p className="text-[11.5px] text-amber-300" role="status">{tools.restartNote}</p>
          : tools.confirmDisconnect ? (
            <p className="text-[11.5px] text-amber-300" role="status">
              The car can&apos;t record until you connect it again.
              {drives?.removable_mode && drives.active === "usb" && (
                <> To unplug the USB drive, use{" "}
                  <Link to={settingsHref({ area: "footage", row: "usb-drive-state" })} className="text-blue-400 underline">Switch to SD now</Link> instead.
                </>
              )}
              {drives?.removable_mode && drives.active === "sd" && drives.state?.safe_to_unplug && " The USB drive is not in use: you can unplug it without this."}
            </p>
          ) : tools.carWithoutDrive && <p className="text-[11.5px] text-amber-300" role="status">The car can&apos;t record: its drive is disconnected.</p>}>
          <div className="flex flex-wrap gap-2">
            {/* Health check and Restart Pi are at the top of the page; search results have no top. */}
            {filter && <RowButton onClick={tools.openHealth}>Health check</RowButton>}
            <RowButton onClick={tools.openSpeed}>Speed test</RowButton>
            <RowButton disabled={tools.toggling || !tools.usbReady} onClick={() => { void tools.toggleUsb() }}>{tools.usbLabel}</RowButton>
            {filter && <RestartButton tools={tools} />}
          </div>
        </SettingRow>
        {/* Brings back the Wi-Fi firmware offer after "Don't ask again"
            (shown only where that update applies). */}
        <SettingsBlock id="wifi-firmware">
          <div className="settings-flat -mt-px"><WifiFirmwareOfferSection /></div>
        </SettingsBlock>
      </SettingsGroup>

      {isPi5 && <ClockBattery />}

      <BackupRestore version={version} hostname={hostname} onRunSetup={runSetup} setupBusy={setupBusy} />

      <SettingsGroup title="About">
        <SettingRow id="about">
          <div className="flex flex-wrap gap-2">
            <LinkButton href="https://github.com/Sentry-Six/Sentry-USB-Rusty">GitHub repository ↗</LinkButton>
            <LinkButton href="https://discord.gg/9QZEzVwdnt">Discord community ↗</LinkButton>
            {/* Served from web/public; tools/third-party-notices.py writes it. */}
            <LinkButton href="/THIRD-PARTY-NOTICES.txt">Open-source licenses ↗</LinkButton>
          </div>
        </SettingRow>
      </SettingsGroup>

      <AdvancedGroup>
        <SettingRow settingKey="TEMPERATURE_WARNING" label="Temperature warning">
          <TemperatureInput settingKey="TEMPERATURE_WARNING" label="Temperature warning" fahrenheit={fahrenheit} />
        </SettingRow>
        <SettingRow settingKey="TEMPERATURE_CAUTION" label="Temperature caution">
          <TemperatureInput settingKey="TEMPERATURE_CAUTION" label="Temperature caution" fahrenheit={fahrenheit} />
        </SettingRow>
        <TextSetting settingKey="TEMPERATURE_INTERVAL" label="Temperature log interval" placeholder="60" small suffix="min" />
        <SettingRow settingKey="TEMPERATURE_POSTARCHIVE" label="Log temperature after each archive">
          <RowSwitch label="Log temperature after each archive" checked={postArchiveOn} disabled={!postArchive.ready}
            onChange={(on) => postArchive.set(on ? (postArchive.saved === "" ? "" : "true") : "false")} />
        </SettingRow>
        <TextSetting settingKey="CPU_GOVERNOR" label="CPU governor" placeholder="conservative" />
        <TextSetting settingKey="DIRTY_BACKGROUND_BYTES" label="Dirty background bytes" placeholder="65536" small />
        <SettingRow id="root-size" label="Root size">
          <span className="text-xs font-medium text-slate-300">Locked after first setup</span>
        </SettingRow>
        <SettingRow id="config-editor" label="Configuration file">
          <ConfigEditorButton />
        </SettingRow>
      </AdvancedGroup>

      <DeviceModals tools={tools} />
    </>
  )
}
