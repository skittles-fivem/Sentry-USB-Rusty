import assert from "node:assert/strict"
import test from "node:test"
import { createElement } from "react"
import { renderToStaticMarkup } from "react-dom/server"
import { DriveHealthLine } from "./DriveHealth.tsx"
import { detailsLine, diskHealthOf, footageDrive, headline, needsRecheck, toolInstalling, type DriveHealthInfo, type SmartTool } from "./diskHealth.ts"

const NVME: DriveHealthInfo = {
  device: "nvme0n1", roles: ["footage", "system"], kind: "nvme", transport: "nvme", model: "Samsung SSD 980 1TB",
  available: true, health_percent: 87, source: "nvme-percentage-used", level: "ok", smart_passed: true,
  power_on_hours: 4321, warnings: [], reason: null, checked_at: 1_800_000_000,
}
const SD: DriveHealthInfo = {
  ...NVME, device: "mmcblk0", roles: ["system"], kind: "sd", transport: "mmc", model: "SC64G", available: false,
  health_percent: null, source: null, level: "unknown", smart_passed: null, power_on_hours: null,
  reason: "Not available for SD cards: they have no standard health reading",
}
const BRIDGE: DriveHealthInfo = { ...SD, device: "sda", roles: ["footage"], kind: "unknown", transport: "usb", model: null, reason: null }
const HDD: DriveHealthInfo = { ...NVME, device: "sda", kind: "hdd", transport: "usb", health_percent: null, source: null, warnings: ["2 reallocated sectors"], level: "warning" }

const html = (drive: DriveHealthInfo, compact = false) => renderToStaticMarkup(createElement(DriveHealthLine, { drive, compact }))
const text = (markup: string) => markup.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim()

test("a drive with a wear reading shows its percentage, bar, kind and model", () => {
  const out = html(NVME)
  assert.match(text(out), /Drive health: 87%/)
  assert.match(out, /width:87%/)
  assert.match(text(out), /NVMe SSD · Samsung SSD 980 1TB/)
  assert.equal(detailsLine(NVME), "From NVMe Percentage Used · SMART passed · 4,321 h powered on")
  assert.match(out, /title="From NVMe Percentage Used/)
  assert.equal(
    detailsLine({ ...NVME, written_bytes: 13_318_592_512_000, temp_c: 47 }),
    "From NVMe Percentage Used · SMART passed · 4,321 h powered on · 13.3 TB written · 47 °C",
  )
})

test("SD cards and drives without SMART say so instead of a number", () => {
  const sd = text(html(SD))
  assert.match(sd, /Drive health: Not available for SD cards/)
  assert.doesNotMatch(sd, /%/)
  assert.equal(headline(BRIDGE), "Drive doesn't report health")
  assert.doesNotMatch(html(BRIDGE), /width:/)
})

test("hard drives show the SMART verdict and their warnings", () => {
  assert.equal(headline(HDD), "SMART: passed")
  assert.match(text(html(HDD, true)), /2 reallocated sectors/)
  assert.equal(headline({ ...HDD, smart_passed: false }), "SMART: failing")
})

test("the API body is read defensively", () => {
  assert.equal(diskHealthOf({ state: "healthy" }), null)
  assert.equal(diskHealthOf(null), null)
  const disk = diskHealthOf({ disk_health: { checked_at: 1, drives: [SD, BRIDGE] } })
  assert.equal(footageDrive(disk)?.device, "sda")
  assert.equal(footageDrive({ checked_at: null, drives: [SD] }), null)
  // Removable USB car drive: its health, not that of the SD card behind it.
  const usb: DriveHealthInfo = { ...NVME, device: "sda", roles: ["usb"], transport: "usb" }
  assert.equal(footageDrive({ checked_at: 1, drives: [{ ...SD, roles: ["footage", "system"] }, usb] })?.device, "sda")
})

test("the UI asks again while the first check or a Check again is still running", () => {
  assert.equal(needsRecheck(null), false, "older servers: nothing to wait for")
  assert.equal(needsRecheck({ checked_at: null, drives: [] }), true, "never checked")
  assert.equal(needsRecheck({ checked_at: 1, drives: [] }), true, "checked, no drives yet")
  assert.equal(needsRecheck({ checked_at: 1, refreshing: true, drives: [NVME] }), true, "a check is running")
  assert.equal(needsRecheck({ checked_at: 1, refreshing: false, drives: [NVME] }), false)
  assert.equal(needsRecheck({ checked_at: 1, drives: [NVME] }), false)
})

test("the UI keeps asking while smartmontools installs, so the outcome shows without a reload", () => {
  assert.equal(needsRecheck({ checked_at: 1, drives: [NVME], tool: { state: "installing" } }), true)
  assert.equal(toolInstalling({ checked_at: 1, drives: [NVME], tool: { state: "installing" } }), true)
  assert.equal(needsRecheck({ checked_at: 1, drives: [NVME], tool: { state: "failed", error: "x" } }), false)
  assert.equal(needsRecheck({ checked_at: 1, drives: [NVME], tool: { state: "installed" } }), false)
  assert.equal(toolInstalling(null), false)
})

test("a drive waiting for smartmontools says how its automatic install is going", () => {
  const drive: DriveHealthInfo = {
    ...SD, device: "sda", roles: ["footage"], kind: "ssd", transport: "usb", model: "T7", needs_tool: true,
    reason: "smartmontools isn't installed, so the drive's health can't be read (install it with: sudo apt install smartmontools)",
  }
  const line = (tool?: SmartTool) => text(renderToStaticMarkup(createElement(DriveHealthLine, { drive, tool })))
  assert.match(line({ state: "installing", auto: true }), /Drive health: Installing smartmontools…/)
  assert.match(
    line({ state: "failed", error: "Unable to locate package smartmontools", auto: true }),
    /Drive health: smartmontools couldn(?:'|&#x27;)t be installed \(Unable to locate package smartmontools\); it will retry/,
  )
  assert.equal(headline(drive, { state: "failed" }), "smartmontools couldn't be installed; it will retry")
  assert.equal(headline(drive, { state: "missing", auto: true }), "smartmontools isn't installed yet; it will be installed automatically")
  // Turned off, or an older server: the server's own reason.
  assert.match(headline(drive, { state: "missing", auto: false }), /sudo apt install smartmontools/)
  assert.match(line(), /sudo apt install smartmontools/)
  // Drives that don't need smartctl are never affected.
  assert.equal(headline(SD, { state: "installing" }), SD.reason)
  assert.equal(headline(NVME, { state: "failed", error: "x" }), "87%")
})
