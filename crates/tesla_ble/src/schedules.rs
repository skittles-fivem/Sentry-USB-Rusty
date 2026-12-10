//! Tesla's charge and precondition schedules: the Schedule screen of the
//! Tesla app, read and written over BLE with the same car_server messages
//! the official SDK uses (`AddChargeSchedule`, `RemoveChargeSchedule`,
//! `AddPreconditionSchedule`, `RemovePreconditionSchedule`, and the
//! `GetChargeScheduleState` / `GetPreconditioningScheduleState` queries).
//!
//! A schedule travels over the one-line IPC protocol as JSON after the verb
//! (`charge-schedule-add:{...}`), so these types are the wire format between
//! the web API, `sentryusb-ble-action` and the telemetry daemon.
//!
//! Field meanings follow Tesla's vehicle.proto and tesla-control:
//! * `id`: seconds since the epoch when the schedule was made; adding a
//!   schedule with an existing id replaces it (that's how edits work).
//! * `days_of_week`: bit mask, Sunday = 1, Monday = 2 … Saturday = 64
//!   (127 = every day, 62 = weekdays).
//! * times: minutes after midnight, 0–1439, in the car's local time.
//! * `latitude` / `longitude`: where the schedule applies (the car only
//!   runs it there), like "Home" in the app.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::proto::car_server::{
    ChargeSchedule, ChargeScheduleState, LocationState, PreconditionSchedule,
    PreconditioningScheduleState, charge_schedule_state, location_state,
    preconditioning_schedule_state,
};

/// Every day of the week in Tesla's day mask.
pub const ALL_DAYS: i32 = 127;
/// Longest schedule name accepted (the app's own limit is shorter).
pub const MAX_NAME_CHARS: usize = 40;

/// One charge schedule. Start and end are each optional: start only means
/// "start charging at", end only means "charge until", both is a window.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ChargeScheduleJson {
    pub id: u64,
    pub name: String,
    pub days_of_week: i32,
    pub start_enabled: bool,
    pub start_time: i32,
    pub end_enabled: bool,
    pub end_time: i32,
    pub one_time: bool,
    pub enabled: bool,
    pub latitude: f32,
    pub longitude: f32,
}

/// One precondition schedule: have the car ready (cabin and battery) by
/// `precondition_time`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct PreconditionScheduleJson {
    pub id: u64,
    pub name: String,
    pub days_of_week: i32,
    pub precondition_time: i32,
    pub one_time: bool,
    pub enabled: bool,
    pub latitude: f32,
    pub longitude: f32,
}

/// Where the car is now, offered as the place for a new schedule.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq)]
pub struct CarLocation {
    pub latitude: f32,
    pub longitude: f32,
}

/// Everything the Schedules page shows, as the car reported it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleSnapshot {
    pub charge: Vec<ChargeScheduleJson>,
    pub precondition: Vec<PreconditionScheduleJson>,
    /// How many of each the car allows, when it says.
    pub max_charge: Option<u32>,
    pub max_precondition: Option<u32>,
    pub car_location: Option<CarLocation>,
}

fn check_common(name: &str, days: i32, one_time: bool, latitude: f32, longitude: f32) -> Result<()> {
    ensure!(name.chars().count() <= MAX_NAME_CHARS, "schedule name is longer than {MAX_NAME_CHARS} characters");
    ensure!(!name.chars().any(char::is_control), "schedule name has control characters");
    // A one-time schedule may leave the days empty (it runs next time the
    // time comes round); a repeating one needs at least one day.
    ensure!((0..=ALL_DAYS).contains(&days), "days of week must be a mask from 0 to 127");
    ensure!(one_time || days != 0, "pick at least one day, or make it one-time");
    ensure!(latitude.is_finite() && (-90.0..=90.0).contains(&latitude), "latitude must be between -90 and 90");
    ensure!(longitude.is_finite() && (-180.0..=180.0).contains(&longitude), "longitude must be between -180 and 180");
    // 0,0 is in the ocean: it means no location was filled in, and the car
    // would never run the schedule.
    ensure!(latitude != 0.0 || longitude != 0.0, "the schedule needs a location");
    Ok(())
}

fn check_minutes(what: &str, minutes: i32) -> Result<()> {
    ensure!((0..1440).contains(&minutes), "{what} must be a time of day (0 to 1439 minutes after midnight)");
    Ok(())
}

impl ChargeScheduleJson {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "schedule id is missing");
        check_common(&self.name, self.days_of_week, self.one_time, self.latitude, self.longitude)?;
        ensure!(self.start_enabled || self.end_enabled, "a charge schedule needs a start time, an end time, or both");
        if self.start_enabled {
            check_minutes("start time", self.start_time)?;
        }
        if self.end_enabled {
            check_minutes("end time", self.end_time)?;
        }
        Ok(())
    }

    pub fn to_proto(&self) -> ChargeSchedule {
        ChargeSchedule {
            id: self.id,
            name: self.name.clone(),
            days_of_week: self.days_of_week,
            start_enabled: self.start_enabled,
            start_time: self.start_time,
            end_enabled: self.end_enabled,
            end_time: self.end_time,
            one_time: self.one_time,
            enabled: self.enabled,
            latitude: self.latitude,
            longitude: self.longitude,
        }
    }

    pub fn from_proto(s: &ChargeSchedule) -> Self {
        Self {
            id: s.id,
            name: s.name.clone(),
            days_of_week: s.days_of_week,
            start_enabled: s.start_enabled,
            start_time: s.start_time,
            end_enabled: s.end_enabled,
            end_time: s.end_time,
            one_time: s.one_time,
            enabled: s.enabled,
            latitude: s.latitude,
            longitude: s.longitude,
        }
    }
}

impl PreconditionScheduleJson {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.id != 0, "schedule id is missing");
        check_common(&self.name, self.days_of_week, self.one_time, self.latitude, self.longitude)?;
        check_minutes("ready-by time", self.precondition_time)
    }

    pub fn to_proto(&self) -> PreconditionSchedule {
        PreconditionSchedule {
            id: self.id,
            name: self.name.clone(),
            days_of_week: self.days_of_week,
            precondition_time: self.precondition_time,
            one_time: self.one_time,
            enabled: self.enabled,
            latitude: self.latitude,
            longitude: self.longitude,
        }
    }

    pub fn from_proto(s: &PreconditionSchedule) -> Self {
        Self {
            id: s.id,
            name: s.name.clone(),
            days_of_week: s.days_of_week,
            precondition_time: s.precondition_time,
            one_time: s.one_time,
            enabled: s.enabled,
            latitude: s.latitude,
            longitude: s.longitude,
        }
    }
}

/// Parse and check the JSON after `charge-schedule-add:`.
pub fn parse_charge_schedule(raw: &str) -> Result<ChargeScheduleJson> {
    let s: ChargeScheduleJson = serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("charge schedule JSON: {e}"))?;
    s.validate()?;
    Ok(s)
}

/// Parse and check the JSON after `precondition-schedule-add:`.
pub fn parse_precondition_schedule(raw: &str) -> Result<PreconditionScheduleJson> {
    let s: PreconditionScheduleJson =
        serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("precondition schedule JSON: {e}"))?;
    s.validate()?;
    Ok(s)
}

/// Parse the id after a `*-schedule-remove:` verb.
pub fn parse_schedule_id(raw: &str) -> Result<u64> {
    match raw.trim().parse::<u64>() {
        Ok(id) if id != 0 => Ok(id),
        _ => bail!("schedule id must be a positive whole number"),
    }
}

/// Build the page's snapshot from the car's replies. The location is
/// optional: schedules still show when the car won't say where it is.
pub fn snapshot(
    charge: Option<&ChargeScheduleState>,
    precondition: Option<&PreconditioningScheduleState>,
    location: Option<&LocationState>,
) -> ScheduleSnapshot {
    let car_location = location.and_then(|l| {
        let location_state::OptionalLatitude::Latitude(latitude) = l.optional_latitude?;
        let location_state::OptionalLongitude::Longitude(longitude) = l.optional_longitude?;
        (latitude != 0.0 || longitude != 0.0).then_some(CarLocation { latitude, longitude })
    });
    ScheduleSnapshot {
        charge: charge
            .map(|c| c.charge_schedules.iter().map(ChargeScheduleJson::from_proto).collect())
            .unwrap_or_default(),
        precondition: precondition
            .map(|p| p.precondition_schedules.iter().map(PreconditionScheduleJson::from_proto).collect())
            .unwrap_or_default(),
        max_charge: charge.and_then(|c| {
            c.optional_max_num_charge_schedules
                .map(|charge_schedule_state::OptionalMaxNumChargeSchedules::MaxNumChargeSchedules(n)| n)
        }),
        max_precondition: precondition.and_then(|p| {
            p.optional_max_num_precondition_schedules.map(
                |preconditioning_schedule_state::OptionalMaxNumPreconditionSchedules::MaxNumPreconditionSchedules(n)| n,
            )
        }),
        car_location,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn charge() -> ChargeScheduleJson {
        ChargeScheduleJson {
            id: 1_765_000_000,
            name: "Home".into(),
            days_of_week: 62,
            start_enabled: true,
            start_time: 23 * 60,
            end_enabled: true,
            end_time: 6 * 60,
            one_time: false,
            enabled: true,
            latitude: 40.5,
            longitude: -105.1,
        }
    }

    fn precondition() -> PreconditionScheduleJson {
        PreconditionScheduleJson {
            id: 1_765_000_001,
            name: "Work".into(),
            days_of_week: 62,
            precondition_time: 7 * 60 + 30,
            one_time: false,
            enabled: true,
            latitude: 40.5,
            longitude: -105.1,
        }
    }

    #[test]
    fn schedules_round_trip_through_json_and_proto() {
        let c = charge();
        let json = serde_json::to_string(&c).unwrap();
        assert!(json.contains("\"daysOfWeek\":62") && json.contains("\"startTime\":1380"));
        assert_eq!(parse_charge_schedule(&json).unwrap(), c);
        assert_eq!(ChargeScheduleJson::from_proto(&c.to_proto()), c);

        let p = precondition();
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.contains("\"preconditionTime\":450"));
        assert_eq!(parse_precondition_schedule(&json).unwrap(), p);
        assert_eq!(PreconditionScheduleJson::from_proto(&p.to_proto()), p);
        // No newline can reach the one-line IPC protocol: JSON escapes it.
        let mut named = p.clone();
        named.name = "a\nb".into();
        assert!(!serde_json::to_string(&named).unwrap().contains('\n'));
    }

    #[test]
    fn bad_schedules_are_refused() {
        type Change = Box<dyn Fn(&mut ChargeScheduleJson)>;
        let bad: Vec<Change> = vec![
            Box::new(|s| s.id = 0),
            Box::new(|s| s.days_of_week = 0),
            Box::new(|s| s.days_of_week = 128),
            Box::new(|s| { s.start_enabled = false; s.end_enabled = false; }),
            Box::new(|s| s.start_time = 1440),
            Box::new(|s| s.end_time = -1),
            Box::new(|s| { s.latitude = 0.0; s.longitude = 0.0; }),
            Box::new(|s| s.latitude = 91.0),
            Box::new(|s| s.longitude = f32::NAN),
            Box::new(|s| s.name = "x".repeat(41)),
            Box::new(|s| s.name = "a\u{7}b".into()),
        ];
        for (i, change) in bad.iter().enumerate() {
            let mut s = charge();
            change(&mut s);
            assert!(s.validate().is_err(), "case {i} should be refused");
        }
        // One-time may leave the days empty; an end-only schedule is fine.
        let mut s = charge();
        s.one_time = true;
        s.days_of_week = 0;
        s.start_enabled = false;
        s.start_time = 5000; // ignored while start is off
        s.validate().unwrap();

        let mut p = precondition();
        p.precondition_time = 1440;
        assert!(p.validate().is_err());
        assert!(parse_precondition_schedule("{not json").is_err());
        assert!(parse_schedule_id("0").is_err());
        assert!(parse_schedule_id("abc").is_err());
        assert_eq!(parse_schedule_id(" 1765000000 ").unwrap(), 1_765_000_000);
    }

    #[test]
    fn snapshot_reads_lists_limits_and_location() {
        let charge_state = ChargeScheduleState {
            charge_schedules: vec![charge().to_proto()],
            optional_max_num_charge_schedules: Some(
                charge_schedule_state::OptionalMaxNumChargeSchedules::MaxNumChargeSchedules(10),
            ),
            ..Default::default()
        };
        let pre_state = PreconditioningScheduleState {
            precondition_schedules: vec![precondition().to_proto()],
            ..Default::default()
        };
        let location = LocationState {
            optional_latitude: Some(location_state::OptionalLatitude::Latitude(40.5)),
            optional_longitude: Some(location_state::OptionalLongitude::Longitude(-105.1)),
            ..Default::default()
        };
        let snap = snapshot(Some(&charge_state), Some(&pre_state), Some(&location));
        assert_eq!(snap.charge, vec![charge()]);
        assert_eq!(snap.precondition, vec![precondition()]);
        assert_eq!(snap.max_charge, Some(10));
        assert_eq!(snap.max_precondition, None);
        assert_eq!(snap.car_location, Some(CarLocation { latitude: 40.5, longitude: -105.1 }));
        // Missing replies give empty lists, and 0,0 is no location.
        let empty = LocationState {
            optional_latitude: Some(location_state::OptionalLatitude::Latitude(0.0)),
            optional_longitude: Some(location_state::OptionalLongitude::Longitude(0.0)),
            ..Default::default()
        };
        let snap = snapshot(None, None, Some(&empty));
        assert!(snap.charge.is_empty() && snap.precondition.is_empty() && snap.car_location.is_none());
    }
}
