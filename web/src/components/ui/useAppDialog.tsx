import { useCallback, useEffect, useRef, useState, type ReactNode } from "react"
import { Modal } from "@/components/ui/Modal"
import { PAGE_ACTION_BUTTON } from "@/components/ui/PageHeader"
import { cn } from "@/lib/utils"

const PRIMARY = "inline-flex min-h-9 items-center justify-center rounded-xl bg-blue-500 px-4 py-2 text-sm font-medium text-slate-950 hover:bg-blue-400 disabled:opacity-50"
const DANGER = "inline-flex min-h-9 items-center justify-center rounded-xl bg-red-600 px-4 py-2 text-sm font-medium text-white hover:bg-red-500 disabled:opacity-50"

interface ConfirmOptions {
  title: ReactNode
  message?: ReactNode
  confirmLabel?: string
  danger?: boolean
}

interface PromptOptions {
  title: ReactNode
  label: string
  initial?: string
  placeholder?: string
  confirmLabel?: string
}

type Pending =
  | ({ kind: "confirm"; resolve: (ok: boolean) => void } & ConfirmOptions)
  | ({ kind: "prompt"; resolve: (value: string | null) => void } & PromptOptions)

/**
 * In-app replacement for window.confirm / window.prompt. Render `dialog`
 * somewhere in the component; `confirm()` and `prompt()` return promises.
 */
export function useAppDialog() {
  const [pending, setPending] = useState<Pending | null>(null)
  const [value, setValue] = useState("")
  const inputRef = useRef<HTMLInputElement>(null)

  const confirm = useCallback((options: ConfirmOptions) => new Promise<boolean>((resolve) => {
    setPending({ kind: "confirm", resolve, ...options })
  }), [])

  const prompt = useCallback((options: PromptOptions) => new Promise<string | null>((resolve) => {
    setValue(options.initial ?? "")
    setPending({ kind: "prompt", resolve, ...options })
  }), [])

  // The Modal focuses its first control (Close); move focus to the field.
  const promptOpen = pending?.kind === "prompt"
  useEffect(() => {
    if (promptOpen) inputRef.current?.select()
  }, [promptOpen])

  const close = (ok: boolean) => {
    if (!pending) return
    if (pending.kind === "confirm") pending.resolve(ok)
    else pending.resolve(ok ? value : null)
    setPending(null)
  }

  const dialog = pending ? (
    <Modal
      title={pending.title}
      size="sm"
      onClose={() => close(false)}
      footer={
        <div className="flex justify-end gap-2">
          <button type="button" className={PAGE_ACTION_BUTTON} onClick={() => close(false)}>Cancel</button>
          <button
            type="button"
            className={pending.kind === "confirm" && pending.danger ? DANGER : PRIMARY}
            disabled={pending.kind === "prompt" && !value.trim()}
            onClick={() => close(true)}
          >
            {pending.confirmLabel ?? "OK"}
          </button>
        </div>
      }
    >
      {pending.kind === "confirm" ? (
        pending.message && <div className="text-sm text-slate-300">{pending.message}</div>
      ) : (
        <form onSubmit={(e) => { e.preventDefault(); if (value.trim()) close(true) }}>
          <label className="block text-xs font-medium text-slate-400">
            {pending.label}
            <input
              ref={inputRef}
              value={value}
              placeholder={pending.placeholder}
              onChange={(e) => setValue(e.target.value)}
              className={cn("mt-1.5 w-full rounded-xl border border-white/10 bg-white/5 px-3 py-2 text-sm text-slate-100 outline-none focus:border-blue-500/50")}
            />
          </label>
        </form>
      )}
    </Modal>
  ) : null

  return { confirm, prompt, dialog }
}
