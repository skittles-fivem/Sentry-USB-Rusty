import assert from "node:assert/strict"
import test from "node:test"
import { camSizeProblem, driveNotice, drivesOf, type Drives, type UsbDisk, type WatchState } from "./usbDrive.ts"

const state = (patch: Partial<WatchState>): WatchState => ({
  state: "usb_active", reason: "", since: 1_790_000_000, dropouts_1h: 0, dropouts_24h: 0, temp_c: null, switching: false,
  switch_back_in_s: null, parked: false, present: true, mounted: true, safe_to_unplug: false, ...patch,
})
const drives = (patch: Partial<WatchState>, more: Partial<Drives> = {}): Drives => ({
  removable_mode: true, prepared: true, unsupported: null, active: "sd", usb_cam_size: "1100G", stores: [], prepare: null,
  state: state(patch), ...more,
})

test("no notice while the car is on the USB drive, or without the mode", () => {
  assert.equal(driveNotice(null), null)
  assert.equal(driveNotice(drives({})), null)
  assert.equal(driveNotice(drives({ state: "away" }, { removable_mode: false })), null)
  assert.equal(driveNotice(drives({}, { state: null })), null)
})

test("each state away from the USB drive says so", () => {
  assert.match(driveNotice(drives({ state: "away", reason: "unplugged" }))!.title, /^USB drive away since /)
  assert.match(driveNotice(drives({ state: "away", reason: "unplugged" }))!.text, /^Unplugged\. The car records to the SD card/)
  assert.match(driveNotice(drives({ state: "returning", switch_back_in_s: 45 }))!.text, /about 45 s/)
  assert.match(driveNotice(drives({ state: "returning", switch_back_in_s: 0 }))!.text, /next quiet moment/)
  assert.match(driveNotice(drives({ state: "held", dropouts_1h: 3, temp_c: 61 }))!.text, /3 times in 1 h \(61 °C\)/)
  assert.equal(driveNotice(drives({ state: "needs_attention", reason: "x" }))!.tone, "red")
})

test("safe to unplug is only said when the drive was really let go", () => {
  const parked = { state: "away", parked: true } as const
  assert.match(driveNotice(drives({ ...parked, safe_to_unplug: false }))!.text, /Wait/)
  assert.match(driveNotice(drives({ ...parked, safe_to_unplug: true }))!.text, /safe to unplug/)
})

test("only a real answer is taken", () => {
  assert.equal(drivesOf({}), null)
  assert.equal(drivesOf(null), null)
  assert.ok(drivesOf(drives({})))
})

test("the size box", () => {
  const disk = { size_bytes: 2_000_365_289_472 } as UsbDisk
  assert.equal(camSizeProblem("1100", disk), null)
  assert.ok(camSizeProblem("", disk))
  assert.ok(camSizeProblem("5", disk))
  assert.ok(camSizeProblem("1900", disk))
})
