// The spec's trust statement (B.6), word for word, and the final kill switch
// (B.7). A test compares them with docs/spec/car-control.md.

import { GROUPS } from "./api"

export const TRUST_INTRO =
  "By default, car commands need no password and no 2FA code. Anyone signed in with a permission can run a command with one click (T0) or one confirm (T1, T2). That includes unlocking and opening the car."

export const TRUST_POINTS: { label: string; text: string }[] = [
  {
    label: "Ask for my password",
    text: "(per user) is off: anyone with your signed-in session (an unlocked browser or phone, a stolen session cookie) can open the car. On: they also need your password.",
  },
  {
    label: "Ask for my 2FA code",
    text: "(per user) is off: anyone with your session (and your password, if it is asked for) can open the car. On: they also need your authenticator.",
  },
  {
    label: "Car code",
    text: "(per car, the switch on the Pi) is off: this server, or anyone who takes it over, can send every command enabled for the car, including unlock, as if it held a car key; the steps above are checked by this server only and do not stop that. On: risky (T2) commands, which include every command that opens the car, also need a code that only the Pi checks, so a hacked server cannot open the car. It can still send the T0 and T1 commands that are enabled.",
  },
  {
    label: "",
    text: "An admin may require more for the users and cars they manage; you can add more, never less.",
  },
]

export const TRUST_CLOSING =
  "The Pi's key in the car is a full key: if the Pi is stolen or hacked, remove its key in the car (Controls > Locks > Keys on the car's screen). The Pi's allow list is a policy, not a lock."

export const KILL_SWITCH = "To cut off the Pi completely: on the car's screen, Controls > Locks, remove the 'Sentry USB' key."

const GROUP_LABELS = Object.values(GROUPS).map((group) => group.label)

/**
 * What this build runs: the E.3 car commands and the S schedule verbs, each
 * group off until the owner turns it on, Park-gated except `wake` (E.2).
 * The Pi's own relock (I.6) and its stop of heating it started (E.2) are not
 * Sentry Mate's commands and are not Park-gated; the master switch off still
 * answers Sentry Mate's own checks (ping, cancel, log sync, key rotation).
 * Not built: `key-add`/`key-temporary` (Q104) and the car's legacy scheduled
 * charging/departure (`lc`/`ld`, Q114).
 */
export const THIS_BUILD =
  "This update runs car commands from Sentry Mate. " +
  `They come in ${GROUP_LABELS.length} groups: ${GROUP_LABELS.slice(0, -1).join(", ")} and ${GROUP_LABELS[GROUP_LABELS.length - 1]}. ` +
  "Each group stays off until you turn it on under Control. No car command runs while the main Control switch is off. " +
  "Every command from Sentry Mate, except Wake, runs only while the car is in Park. " +
  "The Pi may still re-lock the car, or stop heating it started, in any gear. " +
  "Not in this update yet: adding a key or a temporary key, and the car's older scheduled charging and scheduled departure."
