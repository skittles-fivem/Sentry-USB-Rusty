//! Scan for a specific Tesla car's BLE beacon via btleplug.

use std::time::Duration;

use anyhow::{Context, Result, bail};
use btleplug::api::{Central, CentralEvent, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::{Adapter, Manager, Peripheral};
use futures::StreamExt;
use tokio::time::{sleep, timeout};
use tracing::{debug, info, warn};

use crate::local_name::{looks_like_tesla_name, vehicle_local_name};

#[derive(Debug, Clone)]
pub struct ScanResult {
    pub peripheral: Peripheral,
    pub local_name: String,
    /// dBm. Higher (less negative) = stronger.
    pub rssi: Option<i16>,
}

/// Marker (anyhow context): the Pi's own Bluetooth adapter failed (missing,
/// switched off, bluez not running), so the car was never looked for.
#[derive(Debug, Clone, Copy)]
pub struct AdapterFailure;

impl std::fmt::Display for AdapterFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the Pi's Bluetooth adapter failed")
    }
}

/// First BLE adapter btleplug finds. On Linux this is typically `hci0`.
pub async fn first_adapter() -> Result<Adapter> {
    let manager = Manager::new()
        .await
        .context("creating btleplug Manager")?;
    let adapters = manager
        .adapters()
        .await
        .context("listing BLE adapters")?;
    adapters
        .into_iter()
        .next()
        .context("no BLE adapter available — is bluez running?")
}

/// Pick a specific adapter by hci name (e.g. `"hci1"`). Falls back to
/// `first_adapter()` if `name` is `None`, empty, or doesn't match any
/// available adapter — the fallback is logged but not an error,
/// because the wrong adapter on a misconfigured system is still
/// better than refusing to sample at all.
pub async fn adapter_by_name(name: Option<&str>) -> Result<Adapter> {
    let target = name.map(str::trim).filter(|s| !s.is_empty());
    let Some(target) = target else {
        return first_adapter().await;
    };
    let manager = Manager::new()
        .await
        .context("creating btleplug Manager")?;
    let adapters = manager
        .adapters()
        .await
        .context("listing BLE adapters")?;
    for adapter in &adapters {
        // btleplug's adapter_info() returns a string like
        // "hci0 (00:11:22:...)" — we only care about the leading
        // hci index, so substring-match.
        let info = adapter
            .adapter_info()
            .await
            .unwrap_or_else(|_| String::new());
        if info.contains(target) {
            return Ok(adapter.clone());
        }
    }
    info!(
        "configured BLE_ADAPTER={} not found among {:?}; falling back to first",
        target,
        // adapter_info is async so we can't easily list inside the
        // log line without another loop; the count is the cheap
        // diagnostic.
        adapters.len()
    );
    adapters
        .into_iter()
        .next()
        .context("no BLE adapter available — is bluez running?")
}

/// Scan until the given VIN's beacon is found or `timeout_dur` elapses.
pub async fn scan_for_vin(
    adapter: &Adapter,
    vin: &str,
    timeout_dur: Duration,
) -> Result<ScanResult> {
    let expected_name = vehicle_local_name(vin);
    info!("scanning for Tesla (expecting beacon name {})", expected_name);

    let mut events = adapter
        .events()
        .await
        .context("subscribing to btleplug events")
        .context(AdapterFailure)?;
    adapter
        .start_scan(ScanFilter::default())
        .await
        .context("starting BLE scan")
        .context(AdapterFailure)?;

    let scan_result = timeout(timeout_dur, async {
        while let Some(event) = events.next().await {
            let id = match event {
                CentralEvent::DeviceDiscovered(id) | CentralEvent::DeviceUpdated(id) => id,
                _ => continue,
            };
            let Ok(peripheral) = adapter.peripheral(&id).await else {
                continue;
            };
            let Ok(Some(props)) = peripheral.properties().await else {
                continue;
            };
            let Some(name) = props.local_name else { continue };

            if name == expected_name {
                info!("found target vehicle (RSSI {:?})", props.rssi);
                return Ok(ScanResult {
                    peripheral,
                    local_name: name,
                    rssi: props.rssi,
                });
            } else if looks_like_tesla_name(&name) {
                debug!("ignoring different Tesla beacon (RSSI {:?})", props.rssi);
            }
        }
        bail!("event stream ended before finding vehicle")
    })
    .await;

    if let Err(e) = adapter.stop_scan().await {
        warn!("stop_scan failed (continuing): {e}");
    }

    match scan_result {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(e),
        Err(_elapsed) => bail!(
            "scan timed out after {:?} — car may be out of range, asleep, or advertising-paused",
            timeout_dur
        ),
    }
}

/// One-shot scan using the first available adapter, 30s timeout.
pub async fn scan_default(vin: &str) -> Result<ScanResult> {
    let adapter = first_adapter().await?;
    sleep(Duration::from_millis(200)).await;
    scan_for_vin(&adapter, vin, Duration::from_secs(30)).await
}
