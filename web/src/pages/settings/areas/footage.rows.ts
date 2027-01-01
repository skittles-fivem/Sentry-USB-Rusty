import type { SearchRow } from "@/lib/settings/search"

const SAVED = "What gets saved"
const WHERE = "Where it goes"
const VERIFY = "Archive verification"
const DRIVES = "Drives the car sees"
const USB = "Removable USB drive"
const STORAGE = "Storage"
const ADVANCED = "Advanced"

export const rows: SearchRow[] = [
  { id: "ARCHIVE_RECENTCLIPS", label: "Recent clips", group: SAVED, keywords: "recentclips archive" },
  { id: "ARCHIVE_RECENTCLIPS_DRIVING_ONLY", label: "Only Recent Clips from driving", group: SAVED, keywords: "parked" },
  { id: "ARCHIVE_SAVEDCLIPS", label: "Saved clips", group: SAVED, keywords: "savedclips archive" },
  { id: "ARCHIVE_SENTRYCLIPS", label: "Sentry clips", group: SAVED, keywords: "sentryclips archive" },
  { id: "ARCHIVE_TRACKMODECLIPS", label: "Track Mode clips", group: SAVED, keywords: "trackmode archive" },

  { id: "ARCHIVE_SYSTEM", label: "Archive to", group: WHERE, keywords: "archive method nas nfs smb cifs rsync rclone none" },
  { id: "nfs-server", label: "NFS server", group: WHERE, keywords: "nas archive server" },
  { id: "NFS_VERSION", label: "NFS version", hint: "Use 4.1 only if your NAS requires it", group: WHERE },
  { id: "nfs-export", label: "Export path", group: WHERE, keywords: "nfs share" },
  { id: "smb-server", label: "Server", group: WHERE, keywords: "smb cifs archive server nas" },
  { id: "smb-share", label: "Share name", hint: "The share name only, not a full path", group: WHERE, keywords: "smb cifs" },
  { id: "SHARE_USER", label: "Username", group: WHERE, keywords: "smb cifs" },
  { id: "SHARE_PASSWORD", label: "Password", group: WHERE, keywords: "smb cifs" },
  { id: "RSYNC_SERVER", label: "Server", group: WHERE, keywords: "rsync archive server" },
  { id: "RSYNC_USER", label: "Username", group: WHERE, keywords: "rsync" },
  { id: "RSYNC_PATH", label: "Remote path", group: WHERE, keywords: "rsync" },
  { id: "RSYNC_SSH_PORT", label: "SSH port", group: WHERE, keywords: "rsync" },
  { id: "RSYNC_CHOWN", label: "File owner", hint: "user:group on the server", group: WHERE, keywords: "rsync chown owner permissions root unraid nobody users" },
  { id: "rsync-ssh-key", label: "SSH key", group: WHERE, keywords: "rsync nas generate check existing public key" },
  { id: "RCLONE_DRIVE", label: "Remote name", group: WHERE, keywords: "rclone" },
  { id: "RCLONE_PATH", label: "Remote path", group: WHERE, keywords: "rclone" },
  { id: "rclone-server", label: "Archive server", hint: "For connectivity checks", group: WHERE, keywords: "rclone" },
  { id: "ARCHIVE_PARALLEL_CLIPS", label: "Clips uploaded at once", hint: "Automatic finds the fastest number", group: WHERE, keywords: "parallel simultaneous speed faster slow copies smb cifs upload" },
  { id: "archive-test", label: "Test connection", group: WHERE, keywords: "find shares nfs smb rsync rclone" },

  { id: "archive-verify", label: "Verify archived clips", hint: "Compare each clip on the archive server with the Pi’s copy (SHA-256)", group: VERIFY, keywords: "verify verification sha-256 sha256 checksum archive check" },
  { id: "archive-verify-delete", label: "Delete snapshots once verified twice", group: VERIFY, keywords: "auto delete verified snapshots free space" },
  { id: "archive-verify-now", label: "Verify now", group: VERIFY, keywords: "verify now check again free space delete old footage remove snapshots" },
  { id: "archive-verify-mode", label: "Verification method", group: VERIFY, keywords: "quick basic checksum frames samples verify" },
  { id: "archive-verify-parallel", label: "Clips checked at once", group: VERIFY, keywords: "parallel verify ARCHIVE_VERIFY_PARALLEL" },
  { id: "archive-verify-trust", label: "Trust Sentry Manager's earlier conversions", group: VERIFY, keywords: "unconfirmed re-encoded conversions sentry manager verify" },

  { id: "recording-24h", label: "24-hour recording", hint: "A 1100 GB dashcam drive with exFAT: the car keeps up to 24 hours of recent clips", group: DRIVES, keywords: "24 hour recent clips 1 tb terabyte recording dashcam size" },
  { id: "CAM_SIZE", label: "Dashcam", group: DRIVES, keywords: "size teslacam drive" },
  { id: "MUSIC_SIZE", label: "Music", group: DRIVES, keywords: "size drive" },
  { id: "MUSIC_SHARE_NAME", label: "Music share", group: DRIVES },
  { id: "LIGHTSHOW_SIZE", label: "LightShow", group: DRIVES, keywords: "light show size drive" },
  { id: "BOOMBOX_SIZE", label: "Boombox", group: DRIVES, keywords: "size drive" },
  { id: "DATA_DRIVE", label: "External data drive", group: DRIVES, keywords: "ssd nvme usb" },
  { id: "USE_EXFAT", label: "Use ExFAT filesystem", group: DRIVES },

  { id: "usb-drive", label: "Removable USB drive", hint: "Record on a USB drive you can unplug, and on the SD card while it is away", group: USB, keywords: "ssd unplug remove failover fallback erase prepare external" },
  { id: "usb-drive-state", label: "The car records on", group: USB, keywords: "switch to sd now switch back safe to unplug usb ssd active disconnect eject safely remove" },
  { id: "usb-drive-history", label: "USB drive history", group: USB, keywords: "dropout reset disconnect temperature log" },

  { id: "storage-space", label: "Space", group: STORAGE, keywords: "free used full disk" },
  { id: "storage-snapshots", label: "Snapshots", group: STORAGE },
  { id: "storage-health", label: "Health", group: STORAGE, keywords: "storage xfs" },
  { id: "storage-drive-health", label: "Drive health", group: STORAGE, keywords: "smart wear life ssd nvme emmc disk health percent" },
  { id: "repair-storage", label: "Repair Storage", group: STORAGE, keywords: "storage health check auto repair at boot force fix destructive xfs reboot" },

  { id: "SNAPSHOT_INTERVAL", label: "Snapshot interval", hint: "About 2 min shorter than the car's Recent Clips retention", group: ADVANCED },
  { id: "ARCHIVE_DELAY", label: "Archive delay", group: ADVANCED },
  { id: "DRIVE_MAP_ENABLED", label: "Map drives after archive", group: ADVANCED, keywords: "drive map" },
  { id: "DRIVE_MAP_WHILE_AWAY", label: "Map drives while away", hint: "Turn off if the Pi overheats", group: ADVANCED },
  { id: "ARCHIVE_FALLBACK_RECENTCLIPS", label: "Archive recent clips from the SD card", hint: "Recorded while the USB drive was away", group: ADVANCED, keywords: "removable usb drive fallback" },
  { id: "USB_DRIVE_HOT_C", label: "USB drive too hot at", group: ADVANCED, keywords: "removable ssd temperature" },
  { id: "USB_DRIVE_SMART", label: "Read the USB drive's temperature", group: ADVANCED, keywords: "removable ssd smart" },
  { id: "USB_DRIVE_BOOT_WAIT", label: "Wait for the USB drive at start", group: ADVANCED, keywords: "removable ssd boot" },
  { id: "SHARE_DOMAIN", label: "Domain", group: ADVANCED, keywords: "smb cifs" },
  { id: "CIFS_VERSION", label: "SMB version", group: ADVANCED, keywords: "cifs" },
  { id: "CIFS_NOSERVERINO", label: "Unraid SMB compatibility", hint: "For Unraid shares reporting “Stale file handle”", group: ADVANCED, keywords: "cifs noserverino" },
]
