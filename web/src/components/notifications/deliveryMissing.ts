import { requiredByProvider } from "@/lib/setup/notificationFields"
import { readProviderConfig } from "./providerConfig"

/**
 * True when an alert reaches nobody: no provider is on, and the phone app is
 * off, has no phone paired, or the alert server does not know this Pi.
 * What could not be read says nothing, so it is false then.
 */
export async function deliveryMissing(signal: AbortSignal): Promise<boolean> {
  try {
    const { values } = await readProviderConfig(signal)
    if (Object.entries(values).some(([key, value]) => key in requiredByProvider && value === "true")) return false
    if (values.MOBILE_PUSH_ENABLED !== "true") return true
    const response = await fetch("/api/notifications/paired-devices", { signal })
    const data = await response.json() as { devices?: unknown; error?: unknown; success?: unknown; unknown_device?: unknown }
    if (data.unknown_device === true) return true
    if (!response.ok) return false
    return Array.isArray(data.devices) && data.devices.length === 0 && !data.error && data.success !== false
  } catch {
    return false
  }
}
