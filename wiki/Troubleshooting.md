# Troubleshooting

Most install problems fall into a few buckets. If your issue isn't here, ping **[Discord](https://discord.gg/9QZEzVwdnt)** — answers come fast and we'll add common ones to this page over time.

## Raspberry Pi Imager doesn't ask for Wi-Fi

Imager only shows its customisation steps (Wi-Fi, user, hostname) when Sentry USB is opened through the **.rpi-imager-manifest** file. Picking the `.img.xz` with **Use custom** skips them, and the Pi then can't join your network.

**Try:**

1.  Download [Sentry-USB-for-Raspberry-Pi-Imager.rpi-imager-manifest](https://github.com/Sentry-Six/Sentry-USB-Rusty/releases/latest/download/Sentry-USB-for-Raspberry-Pi-Imager.rpi-imager-manifest) and double-click it.
2.  If double-clicking doesn't open Imager, open Imager and go to **App Options** → **Content Repository** → **Edit** → **Use custom file**, pick the manifest, then **Apply & Restart**.

## Can't reach http://sentryusb.local

The Pi is up but its hostname isn't resolving on your network.

**Try:**

1.  Open your router's admin page and confirm the Pi shows up as `sentryusb`. Use the IP directly in your browser instead (e.g., `http://192.168.1.47`).
2.  On Windows, install **[Bonjour Print Services](https://support.apple.com/kb/DL999)** — Windows doesn't ship with mDNS by default.
3.  Some corporate / mesh / guest WiFi networks block mDNS broadcasts. Try a different network or use the IP.

## The web page stops loading now and then, but recording keeps working

Usually the Pi's Wi-Fi link dropped while the USB drive to the car kept working. This is more common with USB Wi-Fi adapters.

Sentry USB checks the Wi-Fi link every 30 seconds, on the built-in Wi-Fi or a USB adapter. After about 2 minutes without a working link it tries to recover, but only when the problem looks like the adapter and not the network being out of range: your saved network is visible but won't connect, the adapter can't scan or has vanished, or it is connected but can't reach the router. Away from home it does nothing. It reconnects first. If that doesn't help, it resets a USB adapter and its USB port, then reloads the adapter's driver; on the built-in Wi-Fi it resets the Wi-Fi chip instead. It waits at least 10 minutes between attempts and never restarts the Pi. If a step hangs inside the driver, it stops trying until the next restart. Each step is logged in `/mutable/archiveloop.log` (search for `Wi-Fi link watchdog`), and the diagnostics from the last attempt are in `/mutable/wifi-health-latest.txt`. To turn it off, add `export WIFI_LINK_WATCHDOG=no` to `sentryusb.conf`.

**Try:**

1.  Plug a USB Wi-Fi adapter into a **USB 2** (black) port. USB 3 ports interfere with 2.4 GHz Wi-Fi, and some drivers say so in the kernel log.
2.  If the adapter keeps dropping, use the built-in Wi-Fi or another adapter.
3.  Choose **Settings → Network & Remote Access → Connection → Preferred Wi-Fi adapter**. With **USB adapter**, the internal Wi-Fi is a backup: it takes over when the adapter is missing or the watchdog can't bring it back, and hands the connection back once the adapter has worked for a while. Being out of range of your saved networks doesn't count. The row shows which adapter is in use and why the backup is on. **Automatic** (the default) leaves the choice to NetworkManager. You can choose it even while the USB adapter is unplugged or has dropped off USB; it applies once both adapters are there.

If the log says the adapter *moved* (for example `from 2-2 (USB 3) to 1-1.2 (USB 2)`) or *is not on USB*, the adapter dropped off the bus. That points at power or the cable/port: try a powered USB hub or another port.

## The Pi did not come back after a restart

A restart can hang while shutting down, for example on a Wi-Fi driver stuck in the kernel or a network share whose server is gone. Sentry USB now bounds every step:

- Services get at most 30 seconds to stop. This applies to every service on the Pi, not only Sentry USB's (systemd's default is 90 seconds).
- A restart that is still stuck after 3 minutes is forced.
- The hardware watchdog restarts the Pi if systemd's final phase (stopping what is left, unmounting) takes over 2 minutes.
- After that, the kernel shuts the devices down. The hardware watchdog is already off at that point, so a last guard restarts the Pi directly if it is still up 90 seconds later.
- A restart from the web UI is also forced after about 2½ minutes if it has not happened.
 How far each shutdown got is written to `/mutable/shutdown.log`. After the next boot, `/mutable/archiveloop.log` shows its last line (`Previous shutdown last reached`), or says that nothing was recorded after the previous boot (a power cut or a crash). The diagnostics bundle includes the log.

## sentryusb.local stops resolving during setup

Setup reboots the Pi several times, and each reboot drops the `sentryusb.local` name until mDNS re-announces it — which can take a minute, and some networks/browsers cache the failure longer. The Pi itself is fine and setup keeps running on the device.

**Try:**

1.  Open `http://<ip>` in a new tab instead — the setup page shows it while waiting for a reboot, a one-line install prints it at the end, and your router's admin page lists it.
2.  The setup page on the IP picks up right where it left off — setup resumes automatically after every reboot, so nothing is lost.

## Setup loops forever on "Shrinking root partition table"

Older versions could get stuck re-shrinking the root partition again and again. Current versions fix this, so reinstall to get the latest version. SSH into the Pi and run:

```bash
sudo apt update && sudo apt upgrade -y
sudo -i
curl -fsSL https://usb.sentry-six.com | bash
```

If setup then stops with "Root partition could not be shrunk after 3 attempts", start fresh: write the card again by following [Getting Started](Getting-Started), including the Wi-Fi and user steps in Raspberry Pi Imager, and run the setup again.

## Tesla dashcam icon never appears

The car isn't seeing the Pi as a USB drive.

> **On a Pi 3B or 3B+, this can never work.** Their USB ports go through a hub chip that strips USB device (OTG) mode — a hardware limitation no setting can fix. Current versions of setup refuse to run on these boards; see the [FAQ](FAQ#can-i-run-it-on-hardware-other-than-a-raspberry-pi) for the supported list.

**Try:**

1.  **Check the cable** — make sure it's a **USB data cable**, not charge-only. The cheap ones bundled with most USB chargers are charge-only.
2.  On a **Pi Zero 2 W**, connect the Tesla cable to the port labelled **USB**, not **PWR IN**. The `PWR IN` port can power the Pi, but it does not carry the USB data connection the car needs.
3.  On a **Pi 3A+**, the car must be connected to the Pi's USB-A port, which means a **USB-A to USB-A data cable** — an unusual cable most households don't have lying around.
4.  Plug the Pi into a different USB port on the Tesla. Newer cars: glovebox port. Older cars: front console ports.
5.  Power-cycle the Pi (unplug, wait 5 seconds, plug back in).
6.  SSH into the Pi and check the main service: `systemctl status sentryusb`. It includes the USB-gadget functionality; there is no separate `sentryusb-gadget` systemd unit.

## My clips are being saved, but I can't see or access them.

If you know your files are being saved, but Sentry USB can't see them and you are unable to access them, Dashcam Encryption may be enabled on your vehicle. At the moment, Sentry USB does not support Dashcam Encryption and we require that you disable it before use.

To disable it, go to:
<br> Settings → Safety → Dashcam → "Encrypt Dashcam Recordings"

> [!NOTE]
> The "Encrypt Dashcam Recordings" feature is only available for AMD-equipped vehicles.

## BLE Keep Awake stops working / can't pair

The Bluetooth keep-awake holds your Tesla awake by talking to the car over BLE. If pairing fails or the connection drops, **Logs → Bluetooth** has a live diagnostic dump.

**Try:**

1.  **Logs → Bluetooth** — shows which adapter the daemon picked, connection state, sample-DB counts, and the recent sampler journal lines.
2.  Click **Download bundle** on that tab to grab a single text report (full journal, LE params, hciconfig, rfkill, pairing state, dmesg, and the per-minute history) for sharing on Discord — saves a lot of back-and-forth.
3.  Re-pair from **Settings → Car → Bluetooth**: confirm the VIN, click **Re-pair**, stay near the car, and **tap your key card on the center console** when prompted. The pair handler power-cycles the adapter and verifies the link before declaring success.
4.  Reduce nearby BLE keys before re-pairing — Tesla allows only a few active BLE keys, and phones, watches, and BLE commanders can use them all up and block the Pi from pairing.

## CIFS/SMB connection fails

**Try:**

1.  Open **Settings → Footage & Archive**, and under **Advanced** set **SMB version** to `2.0` or `1.0` (some older NAS devices reject SMB3 negotiation), then use **Review & apply**. **Test connection** shows the server's error.
2.  Check your password — special characters sometimes need escaping; try a simpler password as a test.
3.  From the Pi, try mounting manually:
    ```bash
    sudo mount -t cifs //<server>/<share> /mnt -o username=<user>
    ```
    If that errors, the error message tells you exactly what's wrong.

## "Footage drive not found" or storage needs repair

If the web UI says it can't find the footage drive, or a notification says storage repair needs attention:

1.  Check the drive's cable and power (for an external SSD), then restart the Pi.
2.  Open **Settings → Footage & Archive → Storage**, check **Health** and run a repair.
3.  If it says a **destructive repair is required**, ask on [Discord](https://discord.gg/9QZEzVwdnt) before using **Force repair**. A force repair can lose recently recorded clips.

## Still stuck?

*   **[Discord](https://discord.gg/9QZEzVwdnt)** — fastest help, real humans
*   **[Open an issue](https://github.com/Sentry-Six/Sentry-USB-Rusty/issues)** — for reproducible bugs
*   Include: Pi model, what step you're stuck on, exact error message, and the output of `journalctl -u sentryusb -n 100` if relevant.
