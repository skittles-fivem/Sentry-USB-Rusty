import type { SearchRow } from "@/lib/settings/search"

export const rows: SearchRow[] = [
  { id: "carlink-trust", label: "What Sentry Mate control can do", group: "Trust", keywords: "car key trust statement kill switch remove key" },
  { id: "carlink-pairing", label: "Pairing", group: "Pairing", keywords: "sentry mate pair fingerprint broker key smk1 spk1 unpair" },
  { id: "carlink-connection", label: "Connection", group: "Pairing", keywords: "sentry mate broker mqtt connected clock" },
  { id: "carlink-pi-key", label: "This Pi's key", group: "Pairing", keywords: "spk1 new pi key fingerprint copy" },
  {
    id: "carlink-master", label: "Accept commands from Sentry Mate",
    hint: "Off stops any command at once. No code is needed to turn it off.", group: "Control", keywords: "master switch car control remote",
  },
  { id: "carlink-groups", label: "Command groups", group: "Control", keywords: "charging comfort security access alerts media software admin schedules allow list" },
  { id: "carlink-opening", label: "Opening commands per hour", group: "Limits", keywords: "unlock frunk trunk cap limit no limit" },
  { id: "carlink-risky", label: "Risky commands per hour", group: "Limits", keywords: "sentry off pin keys unlock cap limit no limit" },
  { id: "carlink-all", label: "All commands per minute", group: "Limits", keywords: "cap rate limit no limit" },
  { id: "carlink-relock", label: "Lock again after unlock", group: "Control", keywords: "auto relock lock seconds unlock" },
  { id: "carlink-sentry-hold", label: "Sentry hold", group: "Control", keywords: "sentry mode off keep awake release hold" },
  { id: "carlink-car-code-required", label: "Require a car code for risky commands", group: "Car codes", keywords: "car code totp authenticator second factor" },
  { id: "carlink-car-codes", label: "People with a car code", group: "Car codes", keywords: "add person slot authenticator remove" },
  { id: "carlink-log", label: "Pi log", group: "Pi log", keywords: "command log chain history audit" },
]
