import type { SearchRow } from "@/lib/settings/search"

export const rows: SearchRow[] = [
  {
    id: "installed", label: "Installed", group: "This version",
    keywords: "version check for updates install stable pre-release revert to stable release notes developer build return to official release",
  },
  { id: "auto_install_stable_updates", label: "Install stable updates automatically", hint: "After archiving. Restarts the Pi.", group: "Automatic" },
  { id: "auto_update_check", label: "Check after archiving", group: "Automatic" },
  { id: "update_channel", label: "Include pre-releases", group: "Automatic", keywords: "channel prerelease beta" },
  { id: "install_file", label: "Install from a file", group: "Install from a file", keywords: "zip upload update file developer build" },
  {
    id: "system_packages", label: "Raspberry Pi OS packages", group: "Operating system",
    keywords: "apt upgrade security updates debian kernel firmware system packages",
  },
  {
    id: "auto_install_os_packages", label: "Install after archiving", hint: "Restarts the Pi. Kernel & firmware wait for the Install button.",
    group: "Operating system", keywords: "automatic apt upgrade raspberry pi os packages",
  },
  {
    id: "update-source", label: "Update source", group: "Update source",
    keywords: "repo repository github fork official custom test builds download updates from",
  },
]
