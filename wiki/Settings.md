# Settings

Once a Pi is set up, every setting is on the **Settings** page, one setting at a time. The [Setup Wizard](Setup-Wizard-Guide) is only for the first setup of a new Pi; Settings has no way to open it again.

## Finding a setting

Settings is split into nine areas. Each area shows a one-line summary of how it's set, so you can often see what you need without opening it.

| Area | What's in it |
|------|--------------|
| **Footage & Archive** | Which clips are archived and where they go, the drives the car sees, storage space, health and repair, and **Archive now** |
| **Car** | Bluetooth pairing and car data, keeping the car awake, power for a Pi on the 12V outlet, and the home location |
| **Network & Remote Access** | Wi-Fi and Ethernet status, the preferred Wi-Fi adapter (with a USB adapter), the Pi's hostname, the WiFi hotspot, Away Mode, Travel Mode and Sentry Cloud |
| **Notifications** | Where notifications go and which events you hear about |
| **Integrations** | Home Assistant, and community wraps and lock chimes |
| **Display & Units** | The measurement system, temperature, distance and tire pressure units, tire pressure ranges, the time zone, the time server, and the Christmas and New Year themes |
| **Updates** | The installed version, checking for updates, automatic updates, and installing an update from a file |
| **Security & Privacy** | The web login, device counting, and the list of data Sentry USB sends |
| **System & Maintenance** | The Pi's status, health check, speed test, USB connect and disconnect, restart, the clock battery, backup and restore |

To find a setting by name, type in **Search settings** at the top (press `/` to jump to it). Results from every area appear together.

Less common settings sit under **Advanced** at the bottom of an area.

## Settings that restart the Pi

Some settings are applied by running setup, which restarts the Pi. Those are marked **Restart**:

- **Footage & Archive:** the archive method and server, the drive sizes, **Music share**, the external data drive and the filesystem, and under **Advanced** the SMB options.
- **Car:** the keep-awake method and its details, and **Sentry Mode**.
- **Network & Remote Access:** the WiFi access point.
- **Display & Units:** the time zone.
- **Security & Privacy:** the web login.
- **System & Maintenance:** the clock battery.

Nothing is saved as you change it. Your changes wait in a bar at the bottom of the page, which counts them.

When none of them needs a restart, the bar offers **Discard** and **Save**. Save writes them at once: which clips are archived, **Clips uploaded at once** and **Archive delay** count from the next archive, **Snapshot interval** from the next snapshot, and the temperature settings within a minute. A new **Device hostname** applies on Save too: the Pi then answers at the new `<name>.local`, and the row links to it. A few switches outside the Pi's main settings file, such as the notification events and the Community features, still save as you flip them.

**Clips uploaded at once** (Footage & Archive, with an SMB share) sets how many clips an archive copies at the same time. **Automatic** finds the fastest number, up to 24. A number is used without searching. Fewer are copied when little memory is free, for 5 minutes after a failed copy, from the SD card (2 at most) and in Travel Mode (one at a time).

When any of them is marked **Restart**, the bar offers these two buttons instead:

- **Discard** puts those settings back as they were.
- **Review & apply** lists each change, with the old and new value, and asks you to confirm.

So you can change several things across different areas and apply them with one restart.

When you confirm with **Apply & restart**, setup runs. The Pi may restart more than once. Leave it powered until the page says it's done.

**Apply at next restart** saves the changes without restarting. Setup runs the next time the Pi starts, for example when the car wakes, and the Pi restarts once more when it finishes. It needs no internet, unless the change needs software the Pi doesn't have yet, such as a new archive method. Until then Settings shows **Restart pending**, with **Restart now** to apply them straight away. It isn't offered for a change that erases a drive.

If something is missing or doesn't add up (for example an archive server with no share name, or a web username with no password), Review & apply shows **Fix these first** and lists what to correct.

## Changes that erase data

A few settings recreate one of the drives the car sees, which erases what's on that drive. They're marked **Erases drive**:

| Setting | What is erased |
|---------|----------------|
| **Dashcam** size | The dashcam drive is recreated. Clips still inside it are lost. Snapshots and the other drives are kept |
| **Music**, **LightShow** or **Boombox** size | Only that drive is recreated |
| **Use ExFAT filesystem** | Every drive is recreated with the other filesystem (exFAT or FAT32). Snapshots are kept |
| **External data drive** | The drive you select is wiped. A drive it replaces is left as it is |
| **Removable USB drive → Set up a USB drive** | The USB drive you choose is erased, at once, after you type `ERASE`. The SD card is left as it is |

**Use ExFAT filesystem** is off when it was never set, because the Pi then uses FAT32. Turning it on recreates the drives. If the Pi's system can't use exFAT, setup makes FAT32 drives instead.

Review & apply shows these under **Data Will Be Deleted**, with the reason for each, and gives you three choices:

- **Cancel** goes back without applying anything.
- **Skip Data-Affecting Changes** applies your other changes and leaves the drives as they are.
- **Delete Data & Apply All** applies everything.

When no change erases anything, Review & apply says **Your data is safe**: the dashcam drive, snapshots and other drives are kept.

Two more checks:

- **Dashcam size.** 40–60 GB is recommended. A larger dashcam drive leaves less room for snapshots, and Settings warns you from 80 GB up (to 1 TB: from there it's 24-hour recording).
- **Not enough free space.** If larger drives don't fit, Review & apply stops with **Not enough free space**, says how much to free, and links to the Snapshots page.

### 24-hour recording

With Tesla software 2026.14 or later, the car keeps up to 24 hours of recent clips on a drive of 1 TB or more (about 1 hour on small drives). The **24-hour recording** switch, shown when the data drive has room (about 1.5 TB or more), sets the dashcam drive to 1100 GB, just over 1 TB, and turns on exFAT. Both erase the dashcam drive. The rest of the data drive holds hourly snapshots; the Pi releases the oldest when space runs low.

When a dashcam drive of 512 GB or more is made or enlarged, setup also keeps room free for snapshots: the cleanup reserve (10 GB + 3% of the drive) plus about 4 hours of the car's writes (~42 GB an hour). If that doesn't fit, setup stops before changing anything. A dashcam drive that stays the same size isn't checked again, so you can still change the other drives. A drive can be at most 2047 GB. Sizes can be typed in TB, GB or MB, with decimals.

How snapshots are released: a snapshot is kept until its space is needed (or you delete it, or the opt-in `ARCHIVE_AUTO_DELETE_VERIFIED=true` setting removes it once its clips are verified archived). Before every snapshot, and every 30 seconds, the Pi checks free space on the data drive; below the cleanup reserve it releases the oldest snapshots, never the newest and never the car's own drive, waiting for the space of each to come back before releasing another. Snapshots go strictly oldest first: if the oldest one is being read (an archive copy, the viewer), the Pi waits and tries again 30 seconds later rather than releasing newer footage, unless free space is critically low (2 GB + 0.5% of the drive): then the others go first and, if that's not enough, the one being read too, because the car's recording comes first. Each release is written to `archiveloop.log`, and the Dashboard's storage details show how much the snapshots hold.

### A USB drive you can unplug

With **Removable USB drive** the car records on a USB drive (for example a 2 TB SSD), and on the SD card whenever that drive isn't there. You can unplug it to use it for something else, and nothing has to be set up again. Settings, keys, history, music and light shows stay on the SD card.

**Set it up:** the Pi must be set up on its SD card (**External data drive** on *None*). Plug the drive into a blue USB 3 port, then open **Settings → Footage & Archive → Removable USB drive → Set up a USB drive**. It shows what is on the drive now and erases it once you type `ERASE`. 1100 GB for the car's drive gives [24-hour recording](#24-hour-recording); the rest holds snapshots. The SD card keeps its own car drive and footage. A drive that holds a Sentry USB data drive is refused.

**Unplugging it:** press **Switch to SD now** and wait for *safe to unplug*. The same goes for turning **Removable USB drive** off. If you just pull it, or it drops out (heat, power, cable), the car gets the SD card's drive within seconds instead. The clip being written at that moment is cut short, and up to about the last 30 seconds before a sudden dropout can be missing.

**When it comes back:** the Pi checks the drive, waits until it has been stable for a minute, and moves the car back at a quiet moment, after 15 minutes at the latest. A drive that keeps dropping out stays off: 10 minutes after the second time in an hour, and until an hour without dropouts after the third. **Switch back now** skips the wait. After 6 dropouts in a day only that button brings it back, also after a restart. The history shows each dropout with its reason and temperature.

**Your footage:** clips on both drives are archived, from both at the same time when both have some. Clips on an unplugged drive wait until it is back. Recent clips recorded on the SD card meanwhile are archived too, even if **Recent clips** is off (**Advanced → Archive recent clips from the SD card**).

A drive that doesn't look like the one you set up, or whose contents are damaged, is never erased or repaired by itself: the car stays on the SD card and a message tells you. If another USB drive is plugged in instead, the page says that it isn't your car drive.

## Keeping the car awake

**Car → Keep the car awake → While archiving** picks one method: **Bluetooth**, **TeslaFi**, **Tessie**, **Webhook** or **None**. The method's token, VIN or URL and the **Sentry Mode** choice appear under it.

**While using this web app** keeps the car awake while you use the web UI: **Off**, **Start manually** or **While browsing**. It takes effect at once.

## Home location

**Car → Home → Home location** is where you set home: click **Edit on map**, then **Save home location**. Pi power and Away Mode both use it, and **Edit on map** under **Away Mode → Home area** opens the same editor.

If past charges are tagged Home and would end up outside the new area, it offers to keep them under another name (**Keep & move**) or to **Move without keeping them**.

## Travel Mode

Travel Mode is for a Pi that stays online while you drive, for example through a phone hotspot or a travel router in the car. Normally the Pi disconnects its drive from the car to archive; with Travel Mode on, the drive stays connected so the dashcam keeps recording, and the Pi archives in the background at a set pace.

**Travel Mode** is a switch under **Network & Remote Access → Away Mode**, with **How often to take snapshots** and **Retry quickly after failures**. They take effect at once. They can't be changed while an archive is running.

## Units and the holiday themes

**Display & Units → Measurement system** sets temperature, distance and tire pressure together: **Metric** or **Imperial**. You can still set each one on its own below it. The Pi's own temperatures have a separate unit, **Pi temperatures**, under **Advanced**.

**Christmas theme** and **New Year theme** are under **Appearance**. Only one shows at a time: turning one on turns the other off. A theme you turn on shows whatever the date, so you can have Christmas in July.

They also follow the seasons by themselves. Christmas comes on December 1 and goes off December 26; New Year comes on January 1 and goes off January 3. The Pi only does this once its clock has been checked with a time server, so a Pi that starts with the wrong date doesn't switch early. Each year's theme comes on by itself even if you turned last year's off, and turning a theme off lasts for the rest of that season.

To see a theme outside its season, open the web UI with `?holiday=christmas` or `?holiday=new-year` at the end of the address.

## The clock battery

Under **System & Maintenance → Clock battery** (Raspberry Pi 5):

- **Enable RTC Battery support** needs a battery connected to the Pi's J5 header. Without one, the Pi loses the time at every power loss.
- **Enable trickle charging** is **only safe with a rechargeable battery** (ML-2020, ML-2032, LIR2032). A standard CR2032 can leak, rupture or damage the Pi. Settings asks you to confirm that your battery is rechargeable before it turns this on.

## Backup & restore

**System & Maintenance → Backup & restore** has:

- **Keep backups on**: the **Archive Server** (with your footage) or the **Local SSD**.
- The list of configuration backups, each with **Restore**. A backup is made after each archive; **Backup Now** makes one.
- **Import .conf** loads a `sentryusb.conf` file. Its settings wait in the bar at the bottom of the page like any other change, for **Review & apply**. The root size is not imported.
- **Restore from file** restores a `sentryusb-backup-*.json` backup from your computer.
- **Download sentryusb.conf** saves the current settings.

A restore, from the list or from a file, asks you to confirm, then replaces your settings, SSH keys, BLE pairing and notification credentials with the backup's. To apply them, click **Run setup now**; the Pi restarts.

## Where things were before

| Before | Now |
|--------|-----|
| The Setup Wizard, re-run from Settings → System | Each setting is in its own area. The wizard only runs on a new Pi |
| Device → Web App Keep Awake | Car → Keep the car awake → While using this web app |
| Device → Display & Units | Display & Units |
| Device → Keep Accessory | Car → Pi power |
| The home location in Keep Accessory and Away Mode | Car → Home |
| Device → Software Updates and Update Preferences | Updates |
| Car & Network → WiFi and Ethernet | Network & Remote Access → Connection |
| Car & Network → Tesla BLE and BLE Pairing | Car → Bluetooth |
| Car & Network → Away Mode | Network & Remote Access → Away Mode |
| Car & Network → SentryCloud | Network & Remote Access → Sentry Cloud |
| Car & Network → Home Assistant | Integrations → Home Assistant |
| Community → Community Features | Integrations → Community |
| System → Config Backup and Configuration | System & Maintenance → Backup & restore, and the configuration file under Advanced |
| System → Repair Storage | Footage & Archive → Storage |
| System → Privacy | Security & Privacy → Privacy |
| **Archive Sync** at the top of the page | **Archive now** in Footage & Archive |
| **Health Check**, **Speed Test**, the USB button and **Restart Pi** at the top of the page | System & Maintenance → This Pi |
