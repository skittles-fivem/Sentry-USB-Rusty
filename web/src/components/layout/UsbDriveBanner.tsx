import { Link } from "react-router-dom"
import { HardDriveIcon } from "@/components/icons"
import { driveNotice, useDrives } from "@/lib/storage/usbDrive"
import { cn } from "@/lib/utils"

const TONES = {
  amber: "border-amber-500/30 bg-amber-500/10 text-amber-300",
  red: "border-red-500/30 bg-red-500/10 text-red-300",
  blue: "border-blue-400/30 bg-blue-400/10 text-blue-200",
}

/** Which drive the car records on, whenever that is not the USB drive. */
export function UsbDriveBanner() {
  const { drives } = useDrives()
  const notice = driveNotice(drives)
  if (!notice) return null
  return (
    <div role="status" className={cn("mb-4 flex items-start gap-3 rounded-lg border px-4 py-2.5 text-sm", TONES[notice.tone])}>
      <HardDriveIcon className="mt-0.5 h-4 w-4 shrink-0" />
      <p className="flex-1">
        <span className="font-medium">{notice.title}</span>{" "}
        <span className="text-xs opacity-80">{notice.text}</span>
      </p>
      <Link to="/settings?area=footage&row=usb-drive-state" className="shrink-0 text-xs underline">Details</Link>
    </div>
  )
}
