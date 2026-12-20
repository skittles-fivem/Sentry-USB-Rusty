import { useState } from "react"
import { SelectMenu } from "@/components/ui/SelectMenu"
import { InfoIcon, WarningIcon } from "@/components/icons"
import { SIZE_UNIT_LABELS, cleanSizeInput, committedNumber, sizeNumber, sizeUnitOf, sizeUnitOptions, type SizeUnit } from "@/lib/setup/sizes"
import type { StepProps } from "./SetupWizard"

type Unit = SizeUnit

export function SizeInput({
  label,
  field,
  data,
  onChange,
  hint,
  defaultVal,
  warning,
  note,
  disabled,
}: {
  label: string
  field: string
  data: StepProps["data"]
  onChange: StepProps["onChange"]
  hint: string
  defaultVal: string
  warning?: string
  /** Information shown under the field (blue), e.g. about 24-hour recording. */
  note?: string
  disabled?: boolean
}) {
  const raw = data[field] ?? ""

  const numericVal = sizeNumber(raw)

  const [unit, setUnit] = useState<Unit>(() => sizeUnitOf(raw) ?? "G")

  const [localVal, setLocalVal] = useState(numericVal)
  const [focused, setFocused] = useState(false)

  const [observedRaw, setObservedRaw] = useState(raw)
  if (raw !== observedRaw) {
    setObservedRaw(raw)
    const seen = sizeUnitOf(raw)
    if (seen) setUnit(seen)
  }

  const handleFocus = () => {
    if (disabled) return
    setFocused(true)
    setLocalVal(numericVal)
  }

  const handleBlur = () => {
    if (disabled) return
    setFocused(false)
    const cleaned = committedNumber(localVal)
    onChange(field, cleaned ? cleaned + unit : (defaultVal ? defaultVal : ""))
  }

  const handleChange = (v: string) => {
    if (disabled) return
    setLocalVal(cleanSizeInput(v))
  }

  const handleUnitChange = (newUnit: Unit) => {
    if (disabled) return
    setUnit(newUnit)
    const currentNum = committedNumber(focused ? localVal : numericVal)
    if (currentNum) onChange(field, currentNum + newUnit)
  }

  const unitLabel = SIZE_UNIT_LABELS[unit]
  const displayNum = focused ? localVal : numericVal
  const displayText = displayNum
    ? `${displayNum} ${unitLabel}`
    : defaultVal
      ? `${defaultVal} GB`
      : "—"

  const inputCls = disabled
    ? "min-w-0 flex-1 cursor-not-allowed rounded-lg border border-white/5 bg-white/[0.02] px-3 py-2 text-sm text-slate-500 outline-none"
    : "min-w-0 flex-1 rounded-lg border border-white/10 bg-white/5 px-3 py-2 text-sm text-slate-100 placeholder-slate-600 outline-none transition focus:border-blue-500/50 focus:ring-1 focus:ring-blue-500/25"

  return (
    <div className={`rounded-lg border border-white/5 bg-white/[0.02] p-4 ${disabled ? "opacity-70" : ""}`}>
      <div className="mb-2 flex items-center justify-between">
        <label className={`text-sm font-medium ${disabled ? "text-slate-500" : "text-slate-300"}`}>{label}</label>
        <span className={`text-sm font-mono ${disabled ? "text-slate-600" : "text-blue-400"}`}>{displayText}</span>
      </div>
      <div className="flex gap-2">
        <input
          type="text"
          inputMode="decimal"
          aria-label={label}
          value={focused ? localVal : numericVal}
          onChange={(e) => handleChange(e.target.value)}
          onFocus={handleFocus}
          onBlur={handleBlur}
          placeholder={defaultVal}
          disabled={disabled}
          title={disabled ? "Locked after first setup" : undefined}
          className={inputCls}
        />
        <SelectMenu label={`${label} units`} value={unit} onChange={value => handleUnitChange(value as Unit)}
          disabled={disabled} options={sizeUnitOptions(unit)} />
      </div>
      <p className="mt-1 text-xs text-slate-600">{hint}</p>
      {!disabled && warning && numericVal && (
        <div className="mt-2 flex items-start gap-2 rounded-lg border border-amber-500/20 bg-amber-500/5 px-3 py-2">
          <WarningIcon className="mt-0.5 h-3.5 w-3.5 shrink-0 text-amber-400" />
          <p className="text-xs text-amber-300">{warning}</p>
        </div>
      )}
      {!disabled && note && (
        <div className="mt-2 flex items-start gap-2 rounded-lg border border-blue-500/20 bg-blue-500/5 px-3 py-2">
          <InfoIcon className="mt-0.5 h-3.5 w-3.5 shrink-0 text-blue-400" />
          <p className="text-xs text-blue-200">{note}</p>
        </div>
      )}
    </div>
  )
}
