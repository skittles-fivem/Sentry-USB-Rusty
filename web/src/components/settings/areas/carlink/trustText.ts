// The spec's trust statement (B.6), word for word, and the final kill switch
// (B.7). A test compares them with docs/spec/car-control.md.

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

/** What this build answers: Sentry Mate's own checks only. */
export const THIS_BUILD =
  "This update answers only Sentry Mate's own checks (ping, cancel, log sync and key rotation). Car commands come in a later update."
