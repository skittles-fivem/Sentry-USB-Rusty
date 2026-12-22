import assert from "node:assert/strict"
import test from "node:test"

import {
  agoText,
  carCopyText,
  carDeletePath,
  carEditFailure,
  carSaveBody,
  savingWakesCar,
  carEditNote,
  winterHeldText,
  lastActionText,
  originBadgeText,
  syncChipText,
  syncId,
  unaddressableText,
  winterTestText,
  type SyncView,
  WINTER_DEFAULTS,
  batteryHeatLimitText,
  batteryHeatReasonText,
  batteryHeatStatusText,
  batteryHeatTimes,
  batteryHeatTone,
  winterSummary,
  splitDayTimes,
  startOn,
  validateBatteryHeat,
  chargeTimes,
  daySummary,
  dayOn,
  fToC,
  cToF,
  fToInput,
  formatAge,
  manualPreconStatusText,
  formatMinutes,
  formatTempC,
  gearText,
  inputToF,
  inputToMinutes,
  minutesToInput,
  normalizePin,
  pluggedInText,
  preconditionTimes,
  scheduleTitle,
  toggleDay,
  validateCharge,
  validatePrecondition,
  validateWinter,
  winterChanges,
  winterModeText,
  winterStateText,
  winterWindowText,
  type BatteryHeatSchedule,
  type ChargeSchedule,
  type PreconditionSchedule,
  type WinterStatus,
} from "./schedules.ts"

const charge: ChargeSchedule = {
  id: 0, name: "Home", daysOfWeek: 62, startEnabled: true, startTime: 1380, endEnabled: true, endTime: 360,
  oneTime: false, enabled: true, latitude: 45.5, longitude: -122.6,
}
const pre: PreconditionSchedule = {
  id: 0, name: "", daysOfWeek: 127, preconditionTime: 450, oneTime: false, enabled: true, latitude: 45.5, longitude: -122.6,
}

test("day masks read like Tesla's schedule screen", () => {
  assert.equal(daySummary(127, false), "Every day")
  assert.equal(daySummary(62, false), "Weekdays")
  assert.equal(daySummary(65, false), "Weekends")
  assert.equal(daySummary(2 | 8 | 32, false), "Mon, Wed, Fri")
  assert.equal(daySummary(1 | 2, false), "Mon, Sun")
  assert.equal(daySummary(0, true), "One time")
  assert.equal(daySummary(0, false), "No days")
})

test("day chips flip one bit", () => {
  assert.equal(toggleDay(0, 0), 1)
  assert.equal(toggleDay(1, 0), 0)
  assert.equal(toggleDay(62, 6), 126)
  assert.ok(dayOn(64, 6))
  assert.ok(!dayOn(64, 0))
})

test("minutes and time inputs convert both ways", () => {
  assert.equal(minutesToInput(0), "00:00")
  assert.equal(minutesToInput(1380), "23:00")
  assert.equal(minutesToInput(1439), "23:59")
  assert.equal(inputToMinutes("23:00"), 1380)
  assert.equal(inputToMinutes("7:30"), 450)
  assert.equal(inputToMinutes("24:00"), null)
  assert.equal(inputToMinutes(""), null)
})

test("times follow the language's 12- or 24-hour clock without shifting zones", () => {
  assert.match(formatMinutes(1380, "en-US"), /^11:00[\s\u202f]PM$/)
  assert.equal(formatMinutes(1380, "en-GB"), "23:00")
  assert.equal(formatMinutes(0, "en-GB"), "00:00")
  assert.equal(chargeTimes(charge, "en-GB"), "Start 23:00 · End 06:00")
  assert.equal(chargeTimes({ ...charge, endEnabled: false }, "en-GB"), "Start 23:00")
  assert.equal(chargeTimes({ ...charge, startEnabled: false }, "en-GB"), "End 06:00")
  assert.equal(preconditionTimes(pre, "en-GB"), "Ready by 07:30")
})

test("unnamed schedules get the kind as a title", () => {
  assert.equal(scheduleTitle("charge", "  "), "Charge")
  assert.equal(scheduleTitle("precondition", ""), "Precondition")
  assert.equal(scheduleTitle("charge", "Home"), "Home")
})

test("schedule validation mirrors the Pi", () => {
  assert.equal(validateCharge(charge), null)
  assert.equal(validatePrecondition(pre), null)
  assert.match(validateCharge({ ...charge, name: "x".repeat(41) }) ?? "", /40/)
  assert.match(validateCharge({ ...charge, name: "a\tb" }) ?? "", /control/)
  assert.match(validateCharge({ ...charge, daysOfWeek: 0 }) ?? "", /day/)
  assert.equal(validateCharge({ ...charge, daysOfWeek: 0, oneTime: true }), null)
  assert.match(validateCharge({ ...charge, startEnabled: false, endEnabled: false }) ?? "", /start time/)
  assert.match(validateCharge({ ...charge, latitude: 0, longitude: 0 }) ?? "", /real location/)
  assert.match(validatePrecondition({ ...pre, latitude: Number.NaN }) ?? "", /latitude/)
  assert.match(validatePrecondition({ ...pre, preconditionTime: 1440 }) ?? "", /ready-by/)
})

test("temperatures convert and round to whole degrees", () => {
  assert.equal(fToC(32), 0)
  assert.equal(cToF(100), 212)
  assert.equal(formatTempC(11, true), "52°F")
  assert.equal(formatTempC(11, false), "11°C")
  assert.equal(inputToF("40", true), 40)
  assert.equal(inputToF("4", false), 39)
  assert.equal(inputToF("", true), null)
  assert.equal(inputToF("abc", true), null)
  assert.equal(fToInput(40, false), "4")
  assert.equal(fToInput(70, true), "70")
})

test("certificate pins accept colons and any case", () => {
  const hex = "AB".repeat(32)
  assert.equal(normalizePin(hex), "ab".repeat(32))
  assert.equal(normalizePin(hex.match(/../g)!.join(":")), "ab".repeat(32))
  assert.equal(normalizePin(""), "")
  assert.equal(normalizePin("abc"), null)
})

test("winter settings validation mirrors the Pi", () => {
  const ok = { ...WINTER_DEFAULTS, mqttUrl: "mqtts://broker.local:8883" }
  assert.equal(validateWinter(WINTER_DEFAULTS), null)
  assert.equal(validateWinter({ ...ok, enabled: true }), null)
  assert.match(validateWinter({ ...WINTER_DEFAULTS, enabled: true }) ?? "", /Sentry Mate/)
  assert.match(validateWinter({ ...ok, lowF: -21 }) ?? "", /Heat when below/)
  assert.match(validateWinter({ ...ok, lowF: 60, highF: 64 }) ?? "", /Stop at/)
  assert.equal(validateWinter({ ...ok, lowF: 60, highF: 65 }), null)
  assert.equal(WINTER_DEFAULTS.method, "manual")
  for (const method of ["manual", "climate", "max"] as const) assert.equal(validateWinter({ ...ok, method }), null)
  assert.match(validateWinter({ ...ok, method: "seat" as never }) ?? "", /how to heat/)
  assert.equal(validateWinter({ ...ok, windowStart: 1320, windowEnd: 360 }), null)
  assert.match(validateWinter({ ...ok, windowStart: 480, windowEnd: 480 }) ?? "", /must differ/)
  assert.match(validateWinter({ ...ok, windowStart: Number.NaN }) ?? "", /start time/)
  assert.match(validateWinter({ ...ok, windowEnd: 1440 }) ?? "", /end time/)
  assert.match(validateWinter({ ...ok, windowDays: 0 }) ?? "", /one day/)
  assert.equal(validateWinter({ ...ok, windowDays: 1 }), null)
  assert.ok(!("checkMinutes" in WINTER_DEFAULTS))
  assert.match(validateWinter({ ...ok, mqttUrl: "mqtt://broker" }) ?? "", /unencrypted/)
  assert.equal(validateWinter({ ...ok, mqttUrl: "mqtt://broker", mqttAllowPlain: true }), null)
  assert.match(validateWinter({ ...ok, mqttUrl: "https://broker" }) ?? "", /mqtts/)
  assert.match(validateWinter({ ...ok, mqttUrl: "mqtts://broker:70000" }) ?? "", /port/)
  assert.match(validateWinter({ ...ok, mqttPrefix: "/x" }) ?? "", /prefix/)
  assert.match(validateWinter({ ...ok, mqttPrefix: "" }) ?? "", /prefix/)
  assert.equal(validateWinter({ ...ok, mqttPrefix: "car/sm-1" }), null)
  assert.match(validateWinter({ ...ok, mqttPin: "12" }) ?? "", /pin/)
})

test("only changed winter settings are sent", () => {
  const draft = { ...WINTER_DEFAULTS, lowF: 35, mqttPassSet: true }
  assert.deepEqual(winterChanges(WINTER_DEFAULTS, draft), { lowF: 35 })
})

test("manual preconditioning status reads in words", () => {
  assert.equal(manualPreconStatusText("Heating"), "Heating the battery")
  assert.equal(manualPreconStatusText("KeepHot"), "Keeping the battery warm")
  assert.equal(manualPreconStatusText("Idle"), "Idle")
})

test("winter states read in words", () => {
  const base: WinterStatus = {
    state: "off", mqtt: "off", mqttDetail: null, packTempMinC: null, packTempMaxC: null, tempAgeSecs: null,
    canLive: false, inWindow: null, pluggedIn: null, heating: false, heatingMethod: null, heatingSince: null,
    lastAction: null, lastActionAt: null, lastError: null, manualPreconStatus: null, manualPreconStatusAt: null,
  }
  assert.equal(winterStateText(base, true), "Off")
  assert.equal(winterStateText({ ...base, state: "not-configured" }, true), "Not set up")
  assert.equal(winterStateText({ ...base, state: "no-data" }, true), "Waiting for Sentry Mate")
  assert.equal(winterStateText({ ...base, state: "unplugged" }, true), "Not plugged in")
  assert.equal(winterStateText({ ...base, state: "outside-window" }, true), "Outside time window")
  assert.equal(winterStateText({ ...base, state: "waiting", packTempMinC: 11 }, true), "Waiting (battery 51.8°F)")
  assert.equal(winterStateText({ ...base, state: "waiting", packTempMinC: 9 }, false), "Waiting (battery 9.0°C)")
  assert.equal(winterStateText({ ...base, state: "cooldown" }, true), "Cooling down")
  assert.equal(winterStateText({ ...base, state: "error", lastError: "car asleep" }, true), "Error: car asleep")
  assert.match(winterStateText({ ...base, state: "heating", heatingSince: 1_700_000_000 }, true, "en-US"), /^Heating since \d/)
})

test("the time window reads in words", () => {
  assert.match(winterWindowText(WINTER_DEFAULTS, "en-US"), /^5:00\sAM – 8:00\sAM, every day$/)
  assert.match(winterWindowText({ windowStart: 1320, windowEnd: 360, windowDays: 2 }, "en-US"), /^10:00\sPM – 6:00\sAM next day, Mon$/)
  assert.match(winterWindowText({ windowStart: 300, windowEnd: 480, windowDays: 62 }, "en-US"), /, weekdays$/)
})

test("ages read as short phrases", () => {
  assert.equal(formatAge(5), "just now")
  assert.equal(formatAge(300), "5 min ago")
  assert.equal(formatAge(7200), "2 h ago")
  assert.equal(formatAge(86400), "1 day ago")
})

test("the default topic prefix is sentrymate", () => {
  assert.equal(WINTER_DEFAULTS.mqttPrefix, "sentrymate")
  assert.ok(!JSON.stringify(WINTER_DEFAULTS).includes("screenmate"))
  assert.equal(validateWinter({ ...WINTER_DEFAULTS, mqttPrefix: "sentrymate/bingbong" }), null)
})

test("a broker on a custom port is valid", () => {
  const ok = { ...WINTER_DEFAULTS, mqttUrl: "mqtts://192.168.1.3:10101" }
  assert.equal(validateWinter(ok), null)
  assert.equal(validateWinter({ ...ok, enabled: true }), null)
  assert.equal(validateWinter({ ...ok, mqttUrl: "mqtt://192.168.1.3:10101", mqttAllowPlain: true }), null)
  assert.match(validateWinter({ ...ok, mqttUrl: "mqtts://192.168.1.3:0" }) ?? "", /port/)
})

test("warm once mode and target are validated", () => {
  assert.equal(WINTER_DEFAULTS.mode, "range")
  assert.equal(WINTER_DEFAULTS.targetF, 60)
  assert.equal(validateWinter({ ...WINTER_DEFAULTS, mode: "once" }), null)
  assert.match(validateWinter({ ...WINTER_DEFAULTS, mode: "twice" as never }) ?? "", /Warm once/)
  for (const targetF of [32, 59.5, 100]) assert.equal(validateWinter({ ...WINTER_DEFAULTS, mode: "once", targetF }), null)
  for (const targetF of [31, 101, Number.NaN]) assert.match(validateWinter({ ...WINTER_DEFAULTS, mode: "once", targetF }) ?? "", /Warm to/)
  assert.deepEqual(winterChanges(WINTER_DEFAULTS, { ...WINTER_DEFAULTS, mode: "once", targetF: 65 }), { mode: "once", targetF: 65 })
  assert.equal(winterModeText("once"), "Warm once")
  assert.equal(winterModeText("range"), "Keep in range")
})

test("new states, plug source and gear read in words", () => {
  const base: WinterStatus = {
    state: "done", mqtt: "off", mqttDetail: null, packTempMinC: null, packTempMaxC: null, tempAgeSecs: null,
    canLive: false, inWindow: null, pluggedIn: null, heating: false, heatingMethod: null, heatingSince: null,
    lastAction: null, lastActionAt: null, lastError: null, manualPreconStatus: null, manualPreconStatusAt: null,
  }
  assert.equal(winterStateText(base, true), "Done for today")
  assert.equal(winterStateText({ ...base, state: "not-in-park" }, true), "Not in Park")
  assert.equal(pluggedInText(base), "Unknown")
  assert.equal(pluggedInText({ pluggedIn: true, pluggedInSource: "sentry-mate" }), "Yes (Sentry Mate)")
  assert.equal(pluggedInText({ pluggedIn: false, pluggedInSource: "bluetooth" }), "No (Bluetooth)")
  assert.equal(pluggedInText({ pluggedIn: true }), "Yes")
  assert.equal(gearText(base), null)
  assert.equal(gearText({ gear: "P", gearSource: "sentry-mate" }), "Park (Sentry Mate)")
  assert.equal(gearText({ gear: "D", gearSource: null }), "Drive")
})

test("battery heat times, limits and per-day splits", () => {
  const s = { startTime: 360, times: { tue: 300, sat: 600 }, daysOfWeek: 62, oneTime: false }
  assert.equal(batteryHeatTimes(s, "en-US"), "6:00 AM · Tue 5:00 AM")
  assert.equal(batteryHeatTimes({ ...s, oneTime: true }, "en-US"), "6:00 AM")
  assert.equal(startOn(s, 2), 300)
  assert.equal(startOn(s, 1), 360)
  assert.equal(batteryHeatLimitText(30), "up to 30 min")
  assert.equal(batteryHeatLimitText(null), "until the car finishes")
  // Monday's time leads; only differing days are kept, and only selected ones.
  assert.deepEqual(splitDayTimes(62, { mon: 360, tue: 300, wed: 360, thu: 360, fri: 450, sat: 700, sun: 1 }), { startTime: 360, times: { tue: 300, fri: 450 } })
  assert.deepEqual(splitDayTimes(65, { sat: 480, sun: 540 }), { startTime: 480, times: { sun: 540 } })
})

test("battery heat validation mirrors the Pi", () => {
  const ok: BatteryHeatSchedule = { id: 0, name: "", enabled: true, daysOfWeek: 62, oneTime: false, startTime: 360, times: {}, maxMinutes: 30, targetF: null, startBelowF: null }
  assert.equal(validateBatteryHeat(ok, false), null)
  assert.equal(validateBatteryHeat({ ...ok, maxMinutes: null }, false), null)
  assert.match(validateBatteryHeat({ ...ok, maxMinutes: 4 }, false) ?? "", /5 to 120/)
  assert.match(validateBatteryHeat({ ...ok, maxMinutes: 121 }, false) ?? "", /5 to 120/)
  assert.match(validateBatteryHeat({ ...ok, daysOfWeek: 0 }, false) ?? "", /Pick at least one day/)
  assert.match(validateBatteryHeat({ ...ok, startTime: -1 }, false) ?? "", /start time/)
  assert.match(validateBatteryHeat({ ...ok, times: { tue: -1 } }, false) ?? "", /start time for Tue/)
  assert.match(validateBatteryHeat({ ...ok, targetF: 101 }, false) ?? "", /32°F and 100°F/)
  assert.match(validateBatteryHeat({ ...ok, targetF: 101 }, false, false) ?? "", /between 0°C and 38°C/)
  assert.match(validateBatteryHeat({ ...ok, startBelowF: 20 }, true, false) ?? "", /Start only below must be between 0°C and 38°C/)
  assert.equal(validateBatteryHeat({ ...ok, targetF: 60 }, false), null)
  assert.match(validateBatteryHeat({ ...ok, startBelowF: 50 }, false) ?? "", /needs Sentry Mate/)
  assert.equal(validateBatteryHeat({ ...ok, startBelowF: 50 }, true), null)
  assert.match(validateBatteryHeat({ ...ok, startBelowF: 50, targetF: 45 }, true) ?? "", /can't be below/)
})

test("battery heat status reads in words", () => {
  assert.equal(batteryHeatStatusText({ state: "idle", nextRun: null, error: null }), "Idle")
  assert.equal(batteryHeatStatusText({ state: "waiting", reason: "plug-unknown", nextRun: null, error: null }), "Waiting: no plug reading yet")
  assert.equal(batteryHeatStatusText({ state: "done", reason: "car-finished", nextRun: null, error: null }), "Heated, ended: the car finished")
  assert.equal(batteryHeatStatusText({ state: "done", reason: "already-warm", nextRun: null, error: null }), "Skipped: battery already warm")
  assert.equal(
    batteryHeatStatusText({ state: "error", reason: "refused", detail: "The car refused to start battery heating: not allowed", nextRun: null, error: null }),
    "Error: the car refused (The car refused to start battery heating: not allowed)",
  )
  assert.equal(
    batteryHeatStatusText({ state: "error", reason: "stop-failed", detail: "Could not stop battery heating: out of range", nextRun: null, error: null }),
    "Error: the Pi could not confirm that the heating stopped, check the car (Could not stop battery heating: out of range)",
  )
  assert.equal(batteryHeatReasonText("safety-limit"), "2-hour safety limit reached")
  assert.equal(batteryHeatReasonText(null), "")
})

const SYNC: SyncView = {
  ver: 412, n: 231, shared: true, tz: "Europe/Amsterdam", tzUnknown: false, sentMs: 1_000_000,
  carRead: { state: "ok", okMs: 900_000, unaddressable: 0 },
  items: {
    "ch-7": { ver: 410, origin: "car", atMs: 940_000 },
    "bh-1700000000": { ver: 412, origin: "sm", atMs: 988_000 },
    "wu": { ver: 1, origin: "pi", atMs: 400_000 },
  },
  unconfirmed: null, origin: "sm", atMs: 988_000, paired: true,
}

test("the sync chip says what Sentry Mate sees, or why not", () => {
  assert.deepEqual(syncChipText(SYNC, 1_012_000), { tone: "ok", text: "Shared with Sentry Mate · list v412 · sent 12 s ago" })
  assert.equal(syncChipText({ ...SYNC, sentMs: null }, 0)?.text, "Shared with Sentry Mate · list v412 · not sent yet")
  assert.equal(syncChipText({ ...SYNC, shared: false, notShared: "group_off" }, 0)?.text,
    "Not shared: turn on Schedules in Settings › Sentry Mate control")
  assert.equal(syncChipText({ ...SYNC, shared: false, notShared: "tz_unknown" }, 0)?.text, "Set the Pi's time zone to share schedules")
  assert.equal(syncChipText({ ...SYNC, shared: false, notShared: "control_off" }, 0)?.text, "Sentry Mate control is off")
  assert.equal(syncChipText({ ...SYNC, shared: false, paired: false, notShared: "unpaired" }, 0), null)
  assert.equal(syncChipText(null, 0), null)
})

test("rows say who changed them last", () => {
  assert.equal(syncId("charge", 7), "ch-7")
  assert.equal(syncId("precondition", 9), "pc-9")
  assert.equal(syncId("battery-heat", 1700000000), "bh-1700000000")
  const now = 1_000_000
  assert.equal(originBadgeText(SYNC, "bh-1700000000", now), "Set from Sentry Mate · 12 s ago")
  assert.equal(originBadgeText(SYNC, "ch-7", now), "Changed in the car or Tesla app · 1 min ago")
  assert.equal(originBadgeText(SYNC, "wu", now), "Set here · 10 min ago")
  assert.equal(originBadgeText({ ...SYNC, unconfirmed: "ch-7" }, "ch-7", now), "Sent; not read back yet")
  assert.equal(originBadgeText(SYNC, "pc-1", now), null)
  assert.equal(originBadgeText({ ...SYNC, paired: false }, "ch-7", now), null)
  assert.equal(agoText(5_000, 0), "0 s ago")
})

test("the car copy and hidden car schedules read in words", () => {
  assert.match(carCopyText({ ...SYNC, carRead: { state: "asleep", okMs: 900_000, unaddressable: 0 } }, "en-US") ?? "", /^Car copy as of .* \(car asleep\)$/)
  assert.equal(carCopyText({ ...SYNC, carRead: { state: "never", okMs: null, unaddressable: 0 } }), null)
  assert.equal(unaddressableText(SYNC), null)
  assert.equal(unaddressableText({ ...SYNC, carRead: { ...SYNC.carRead, unaddressable: 2 } }), "2 schedules in the car can't be shown in Sentry Mate")
})

test("a tracked test and a release read in words", () => {
  assert.equal(winterTestText({ test: false }), null)
  assert.equal(winterTestText({ test: true, testFrom: "sentry-mate", testEndsInSecs: 1500 }), "Test (from Sentry Mate) · ends in 25 min at the latest")
  assert.equal(winterTestText({ test: true, testFrom: "pi", testEndsInSecs: null }), "Test")
  assert.equal(lastActionText("released"), "Climate was left on because the car is not in Park")
  assert.equal(lastActionText("gave-up"), "Nothing was sent: the Pi could not tell whether the car is in Park")
  assert.equal(lastActionText("manual-precondition-start"), "Start battery heating")
  assert.equal(lastActionText("manual-precondition-stop"), "Stop battery heating")
  assert.equal(lastActionText("climate-on"), "Turn climate on")
  assert.equal(lastActionText("climate-off"), "Turn climate off")
  assert.equal(lastActionText("precondition-max-on"), "Turn Max (Defrost) on")
  assert.equal(lastActionText("precondition-max-off"), "Turn Max (Defrost) off")
  assert.equal(lastActionText("asleep"), "Heating ended: the car is asleep. Nothing was sent")
})

test("a car schedule change carries the page's list version (v1.3, Q106)", () => {
  assert.deepEqual(JSON.parse(carSaveBody({ id: 5, name: "Home" }, 12)), { id: 5, name: "Home", ver: 12 })
  assert.deepEqual(JSON.parse(carSaveBody({ id: 5 }, null)), { id: 5 })
  assert.equal(carDeletePath("charge", 5, 12), "/api/schedules/charge/5?ver=12")
  assert.equal(carDeletePath("precondition", 7, undefined), "/api/schedules/precondition/7")
})

test("a refused car schedule change says why, and reloads when it changed", () => {
  assert.deepEqual(carEditFailure(409, { error: "x", changed: true, ver: 9 }).reload, true)
  assert.match(carEditFailure(409, { changed: true }).message, /changed on the Pi or in the car/)
  assert.deepEqual(carEditFailure(409, { error: "Car schedules can be changed only in Park", notInPark: true }),
    { message: "Car schedules can be changed only in Park", reload: false })
  assert.equal(carEditFailure(409, { gearUnknown: true }).message, "The car's gear could not be read, so nothing was sent")
  assert.equal(carEditFailure(504, { timedOut: true }).message, "Timed out: nothing was sent to the car")
  assert.equal(carEditFailure(500, {}, "delete").message, "Couldn't delete the schedule (500).")
})

test("saving wakes the car only when it was asleep at the last read", () => {
  assert.equal(savingWakesCar(SYNC), false)
  assert.equal(savingWakesCar({ ...SYNC, carRead: { ...SYNC.carRead, state: "asleep" } }), true)
  assert.equal(savingWakesCar(null), false)
})

test("the car-edit note always says a save wakes a sleeping car (Q106)", () => {
  assert.equal(carEditNote(SYNC), "Car schedules can be changed only in Park. Saving wakes the car if it is asleep.")
  assert.equal(carEditNote(null), "Car schedules can be changed only in Park. Saving wakes the car if it is asleep.")
  assert.equal(carEditNote({ ...SYNC, carRead: { ...SYNC.carRead, state: "asleep" } }), "Car schedules can be changed only in Park. Saving will wake the car.")
})

test("the hold of a Stop reads as stopped until the next window (Q111)", () => {
  assert.equal(winterHeldText({ held: true }), "Stopped until the next window")
  assert.equal(winterHeldText({ held: true, state: "waiting" }), "Stopped until the next window")
  assert.equal(winterHeldText({ held: true, state: "heating" }), "Automatic heating held until the next window")
  assert.equal(winterHeldText({ held: false }), null)
  assert.equal(winterHeldText({}), null)
  // Q116: a hold taken before the clock was set lasts until it is set (Q120: or an off and on).
  assert.equal(winterHeldText({ held: true, heldUntilClockSet: true }), "Stopped until the Pi's clock syncs over the internet, or until you switch the warm-up off and on")
  assert.equal(winterHeldText({ held: true, heldUntilClockSet: true, state: "heating" }), "Automatic heating held until the Pi's clock syncs over the internet, or until you switch the warm-up off and on")
  assert.equal(winterHeldText({ held: false, heldUntilClockSet: true }), null)
})

test("a battery heat result says when it was and whether it heated", () => {
  const at = Math.floor(Date.now() / 1000) - 3600
  const base = { at, nextRun: null, error: null }
  const day = new Date(at * 1000).toLocaleString("en-US", { weekday: "short", hour: "numeric", minute: "2-digit" })
  const text = (extra: object) => batteryHeatStatusText({ state: "done", ...base, ...extra } as Parameters<typeof batteryHeatStatusText>[0], "en-US")
  assert.equal(text({ reason: "not-plugged-in" }), `Skipped ${day}: not plugged in`)
  assert.equal(text({ reason: "time-limit" }), `Heated, ended ${day}: time limit reached`)
  assert.equal(text({ reason: "not-in-park", heated: true }), `Heated, ended ${day}: not in Park`)
  assert.equal(text({ reason: "stopped" }), `Stopped ${day}`)
  assert.equal(text({ state: "error", reason: "refused" }), `Failed ${day}: the car refused`)
  assert.equal(batteryHeatTone({ state: "done", reason: "not-plugged-in", ...base }), "warning")
  assert.equal(batteryHeatTone({ state: "done", reason: "already-warm", ...base }), "plain")
})

test("the warm-up's line leads with why it waits", () => {
  const settings = { ...WINTER_DEFAULTS, windowStart: 300, windowEnd: 480 }
  const status = { state: "outside-window", mode: "range", packTempMinC: 6, pluggedIn: true } as unknown as Parameters<typeof winterSummary>[0]
  assert.match(winterSummary(status, settings, true, "en-US"), /^Waiting: outside 5:00\sAM to 8:00\sAM.* · battery 42\.8°F · plugged in$/)
  assert.equal(winterSummary({ ...status, state: "off" }, settings, true), "Off")
  assert.equal(winterSummary({ ...status, state: "unplugged", pluggedIn: false }, settings, true), "Waiting: not plugged in · battery 42.8°F")
})
