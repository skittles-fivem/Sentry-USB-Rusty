import assert from "node:assert/strict"
import test from "node:test"

import {
  WINTER_DEFAULTS,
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
  inputToF,
  inputToMinutes,
  minutesToInput,
  normalizePin,
  preconditionTimes,
  scheduleTitle,
  toggleDay,
  validateCharge,
  validatePrecondition,
  validateWinter,
  winterChanges,
  winterStateText,
  winterWindowText,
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
  assert.equal(winterStateText({ ...base, state: "waiting", packTempMinC: 11 }, true), "Waiting (battery 52°F)")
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
