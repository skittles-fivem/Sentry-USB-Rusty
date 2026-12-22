import { requiredByProvider } from "@/lib/setup/notificationFields"
import { readProviderConfig } from "./providerConfig"

/**
 * True when an alert reaches nobody: no provider is on, and the phone app is
 * off or has no phone paired.
 * What could not be read says nothing, so it is false then.
 */
export async function deliveryMissing(signal: AbortSignal): Promise<boolean> {
  try {
    const { values } = await readProviderConfig(signal)
    if (Object.entries(values).some(([key, value]) => key in requiredByProvider && value === "true")) return false
    if (values.MOBILE_PUSH_ENABLED !== "true") return true
    const response = await fetch("/api/notifications/paired-devices", { signal })
    if (!response.ok) return false
    const data = await response.json() as { devices?: unknown; error?: unknown; success?: unknown }
    return Array.isArray(data.devices) && data.devices.length === 0 && !data.error && data.success !== false
  } catch {
    return false
  }
}
