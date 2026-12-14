import { Callout } from "@/components/settings/rows/SettingsRows"
import { KILL_SWITCH, THIS_BUILD, TRUST_CLOSING, TRUST_INTRO, TRUST_POINTS } from "./trustText"

/** The trust statement (B.6) and the kill switch (B.7), as the spec words them. */
export function TrustStatement() {
  return (
    <div className="space-y-2.5">
      <Callout tone="amber">{THIS_BUILD}</Callout>
      <div data-trust-statement="" className="space-y-2 text-xs leading-relaxed text-slate-300">
        <p>{TRUST_INTRO}</p>
        <ul className="list-disc space-y-1.5 pl-4">
          {TRUST_POINTS.map((point) => (
            <li key={point.text}>
              {point.label && <><b className="font-semibold text-slate-100">{point.label}</b>{" "}</>}
              {point.text}
            </li>
          ))}
        </ul>
        <p>{TRUST_CLOSING}</p>
      </div>
      <p data-kill-switch="" className="text-xs font-medium text-slate-200">{KILL_SWITCH}</p>
    </div>
  )
}
