use crate::calculator::{BrightnessResult, SolarSchedule};
use crate::config::{BrightnessValues, Location, MonitorOverride, MonitorProperty};
use anyhow::Context;
use brightness::blocking::{Brightness, BrightnessDevice};
use itertools::Itertools;
use serde::Serialize;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};
use sunrise_sunset_calculator::SunriseSunsetParameters;
use validator::Validate;
use wildmatch::WildMatch;

#[derive(Debug, Serialize)]
pub struct ApplyResults {
    pub unknown_devices: Vec<String>,
    pub monitors: Vec<MonitorResult>,
    pub sun: SunriseSunsetResult,
    /// Solar calculation failure. Omitted from successful JSON output.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct SunriseSunsetResult {
    pub set: i64,
    pub rise: i64,
    pub visible: bool,
}

impl From<sunrise_sunset_calculator::SunriseSunsetResult> for SunriseSunsetResult {
    fn from(value: sunrise_sunset_calculator::SunriseSunsetResult) -> Self {
        Self {
            set: value.set,
            rise: value.rise,
            visible: value.visible,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MonitorResult {
    pub properties: MonitorProperties,
    pub brightness: Option<BrightnessDetails>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct MonitorProperties {
    pub device_name: String,
    #[cfg(windows)]
    pub device_description: String,
    #[cfg(windows)]
    pub device_key: String,
    #[cfg(windows)]
    pub device_path: String,
}

#[derive(Debug, Serialize)]
pub struct BrightnessDetails {
    pub expiry_time: Option<i64>,
    pub brightness: u32,
    pub brightness_day: u32,
    pub brightness_night: u32,
}

pub struct MonitorOverrideCompiled {
    pub pattern: WildMatch,
    pub key: MonitorProperty,
    pub brightness: Option<BrightnessValues>,
}

impl From<&MonitorOverride> for MonitorOverrideCompiled {
    fn from(value: &MonitorOverride) -> Self {
        Self {
            pattern: WildMatch::new(&value.pattern),
            key: value.key,
            brightness: value.brightness,
        }
    }
}

/// Find the first override that matches this monitor's properties
fn match_monitor<'o>(
    overrides: &'o [MonitorOverrideCompiled],
    monitor: &MonitorProperties,
) -> Option<&'o MonitorOverrideCompiled> {
    let map = monitor.to_map();
    for o in overrides {
        if let Some(value) = map.get(&o.key) {
            if o.pattern.matches(value) {
                return Some(o);
            }
        }
    }
    None
}

pub fn apply_brightness(
    brightness_day: u32,
    brightness_night: u32,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
    location: Location,
    overrides: Vec<MonitorOverride>,
) -> ApplyResults {
    let epoch_time_now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(-1);
    apply_brightness_at(
        epoch_time_now,
        BrightnessValues {
            brightness_day,
            brightness_night,
        },
        transition_mins,
        sunrise_offset_mins,
        sunset_offset_mins,
        location,
        overrides,
    )
}

fn solar_error_results(message: String) -> ApplyResults {
    ApplyResults {
        unknown_devices: vec![],
        monitors: vec![],
        sun: SunriseSunsetResult {
            rise: 0,
            set: 0,
            visible: false,
        },
        error: Some(message),
    }
}

fn compute_solar(
    epoch_time_now: i64,
    location: Location,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
) -> anyhow::Result<(SunriseSunsetResult, SolarSchedule)> {
    anyhow::ensure!(
        epoch_time_now >= 0,
        "System clock is before 1970, so solar times cannot be calculated"
    );
    location
        .validate()
        .context("Invalid location for solar calculation")?;
    let sun = SunriseSunsetParameters::new(epoch_time_now, location.latitude, location.longitude)
        .calculate()
        .context("Unable to calculate solar times")?;
    let schedule = SolarSchedule::new(
        location,
        epoch_time_now,
        epoch_time_now,
        sunrise_offset_mins,
        sunset_offset_mins,
    )
    .context("Unable to calculate solar schedule")?;
    Ok((sun.into(), schedule))
}

fn apply_brightness_at(
    epoch_time_now: i64,
    default_values: BrightnessValues,
    transition_mins: u32,
    sunrise_offset_mins: i32,
    sunset_offset_mins: i32,
    location: Location,
    overrides: Vec<MonitorOverride>,
) -> ApplyResults {
    let overrides = overrides
        .iter()
        .map(MonitorOverrideCompiled::from)
        .collect::<Vec<_>>();
    let (sun, schedule) = match compute_solar(
        epoch_time_now,
        location,
        sunrise_offset_mins,
        sunset_offset_mins,
    ) {
        Ok(computed) => computed,
        Err(e) => {
            let message = format!("{e:#}");
            log::error!("{message}");
            return solar_error_results(message);
        }
    };
    log::debug!("Now: {}, Sun: {:?}", epoch_time_now, sun);

    let mut failed_monitors = vec![];
    let mut devices = vec![];
    brightness::blocking::brightness_devices().for_each(|m| match m {
        Ok(v) => devices.push(v),
        Err(e) => failed_monitors.push(e),
    });
    log::debug!("Monitors: {:?}, Errors: {:?}", devices, failed_monitors);

    let monitor_results = process_devices(
        devices,
        &overrides,
        default_values,
        |values| {
            schedule.calculate(
                values.brightness_day,
                values.brightness_night,
                transition_mins,
                epoch_time_now,
            )
        },
        |device| MonitorProperties::from_device(device).map_err(device_error_message),
        |device, brightness| device.set(brightness).map_err(device_error_message),
    );

    ApplyResults {
        unknown_devices: failed_monitors
            .into_iter()
            .map(device_error_message)
            .collect(),
        monitors: monitor_results,
        sun,
        error: None,
    }
}

fn process_devices<D>(
    devices: Vec<D>,
    overrides: &[MonitorOverrideCompiled],
    default_values: BrightnessValues,
    calculate: impl Fn(BrightnessValues) -> BrightnessResult,
    properties_of: impl Fn(&D) -> Result<MonitorProperties, String>,
    set_brightness: impl Fn(&D, u32) -> Result<(), String>,
) -> Vec<MonitorResult> {
    devices
        .into_iter()
        .map(|device| match properties_of(&device) {
            Err(error) => MonitorResult {
                properties: MonitorProperties::unknown(),
                brightness: None,
                error: Some(error),
            },
            Ok(properties) => {
                let monitor_values = match match_monitor(overrides, &properties) {
                    None => Some(default_values),
                    Some(o) => o.brightness,
                };

                if let Some(values) = monitor_values {
                    let brightness = calculate(values);
                    log::debug!(
                        "Computed brightness for '{}' = {:?} (day={}) (night={})",
                        properties.device_name,
                        brightness,
                        values.brightness_day,
                        values.brightness_night
                    );

                    let error = set_brightness(&device, brightness.brightness).err();
                    if let Some(err) = error.as_ref() {
                        log::error!(
                            "Failed to set brightness for '{}': {}",
                            properties.device_name,
                            err
                        );
                    } else {
                        log::info!(
                            "Successfully set brightness for '{}' to {}%",
                            properties.device_name,
                            brightness.brightness
                        );
                    }

                    MonitorResult {
                        properties,
                        brightness: Some(BrightnessDetails {
                            expiry_time: brightness.expiry_time,
                            brightness: brightness.brightness,
                            brightness_day: values.brightness_day,
                            brightness_night: values.brightness_night,
                        }),
                        error,
                    }
                } else {
                    log::info!(
                        "Skipping '{}' due to monitor override",
                        properties.device_name
                    );
                    MonitorResult {
                        properties,
                        brightness: None,
                        error: None,
                    }
                }
            }
        })
        .sorted_by_key(|m| m.properties.device_name.clone())
        .collect::<Vec<_>>()
}

fn device_error_message(error: brightness::Error) -> String {
    // The outer error alone omits the OS/driver failure needed for diagnosis.
    format!("{:#}", anyhow::Error::new(error))
}

impl MonitorProperties {
    fn from_device(device: &BrightnessDevice) -> Result<Self, brightness::Error> {
        #[cfg(windows)]
        use brightness::blocking::windows::BrightnessExt;
        Ok(Self {
            device_name: device.device_name()?,
            #[cfg(windows)]
            device_description: device.device_description()?,
            #[cfg(windows)]
            device_key: device.device_registry_key()?,
            #[cfg(windows)]
            device_path: device.device_path()?,
        })
    }

    pub fn unknown() -> Self {
        Self {
            device_name: "<unknown>".to_string(),
            #[cfg(windows)]
            device_description: String::new(),
            #[cfg(windows)]
            device_key: String::new(),
            #[cfg(windows)]
            device_path: String::new(),
        }
    }

    pub fn to_map(&self) -> HashMap<MonitorProperty, &str> {
        let mut map = HashMap::<_, &str>::new();
        map.insert(MonitorProperty::DeviceName, &self.device_name);
        #[cfg(windows)]
        {
            map.insert(MonitorProperty::DeviceDescription, &self.device_description);
            map.insert(MonitorProperty::DeviceKey, &self.device_key);
            map.insert(MonitorProperty::DevicePath, &self.device_path);
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_errors_preserve_the_underlying_cause() {
        let cause = std::io::Error::other("Enumeration access denied");
        let error = brightness::Error::ListingDevicesFailed(Box::new(cause));
        let message = device_error_message(error);
        assert!(message.contains("Failed to list brightness devices"));
        assert!(message.contains("Enumeration access denied"));
    }

    #[test]
    fn first_matching_override_wins_including_disabled_monitors() {
        let monitor = MonitorProperties {
            device_name: "Display-1".into(),
            #[cfg(windows)]
            device_description: "External".into(),
            #[cfg(windows)]
            device_key: "Key".into(),
            #[cfg(windows)]
            device_path: "Path".into(),
        };
        let overrides = [
            MonitorOverride {
                pattern: "Other*".into(),
                key: MonitorProperty::DeviceName,
                brightness: None,
            },
            MonitorOverride {
                pattern: "Display*".into(),
                key: MonitorProperty::DeviceName,
                brightness: None,
            },
            MonitorOverride {
                pattern: "*".into(),
                key: MonitorProperty::DeviceName,
                brightness: Some(BrightnessValues {
                    brightness_day: 80,
                    brightness_night: 20,
                }),
            },
        ]
        .iter()
        .map(MonitorOverrideCompiled::from)
        .collect::<Vec<_>>();
        assert!(match_monitor(&overrides, &monitor)
            .unwrap()
            .brightness
            .is_none());
        assert_eq!(
            match_monitor(&overrides[2..], &monitor)
                .unwrap()
                .brightness
                .unwrap()
                .brightness_day,
            80
        );
        assert!(match_monitor(&overrides[..1], &monitor).is_none());
    }

    fn test_properties(device_name: &str) -> MonitorProperties {
        MonitorProperties {
            device_name: device_name.into(),
            #[cfg(windows)]
            device_description: "Test".into(),
            #[cfg(windows)]
            device_key: "Test".into(),
            #[cfg(windows)]
            device_path: "Test".into(),
        }
    }

    #[test]
    fn solar_errors_are_reported_instead_of_panicking() {
        let location = Location {
            latitude: 48.8566,
            longitude: 2.3522,
        };
        let default_values = BrightnessValues {
            brightness_day: 100,
            brightness_night: 60,
        };
        let before_1970 = apply_brightness_at(-1, default_values, 40, 0, 0, location, vec![]);
        let message = before_1970.error.as_deref().unwrap_or_default();
        assert!(message.contains("1970"), "{message}");
        assert!(before_1970.monitors.is_empty());
        assert!(before_1970.unknown_devices.is_empty());
        let invalid = apply_brightness_at(
            1_700_000_000,
            default_values,
            40,
            0,
            0,
            Location {
                latitude: 91.0,
                longitude: 2.3522,
            },
            vec![],
        );
        assert!(invalid.error.is_some());
        assert!(invalid.monitors.is_empty());
    }

    #[test]
    fn unreadable_monitor_does_not_block_other_monitors() {
        let location = Location {
            latitude: 48.8566,
            longitude: 2.3522,
        };
        let epoch = 1_700_000_000;
        let schedule = SolarSchedule::new(location, epoch, epoch, 0, 0).unwrap();
        let results = process_devices(
            vec!["good", "bad"],
            &[],
            BrightnessValues {
                brightness_day: 100,
                brightness_night: 60,
            },
            |values| {
                schedule.calculate(values.brightness_day, values.brightness_night, 40, epoch)
            },
            |device| {
                if *device == "good" {
                    Ok(test_properties("good"))
                } else {
                    Err("screen disconnected".to_string())
                }
            },
            |_, _| Ok(()),
        );
        assert_eq!(results.len(), 2);
        let good = results
            .iter()
            .find(|m| m.properties.device_name == "good")
            .unwrap();
        assert!(good.brightness.is_some());
        assert!(good.error.is_none());
        let failed = results.iter().find(|m| m.error.is_some()).unwrap();
        assert!(failed.brightness.is_none());
        assert!(failed.error.as_deref().unwrap().contains("disconnected"));
    }

    #[test]
    fn success_json_omits_the_error_field() {
        let success = ApplyResults {
            unknown_devices: vec![],
            monitors: vec![],
            sun: SunriseSunsetResult {
                rise: 1,
                set: 2,
                visible: true,
            },
            error: None,
        };
        assert!(!serde_json::to_string(&success)
            .unwrap()
            .contains("\"error\""));
        let failure = solar_error_results("boom".to_string());
        assert!(serde_json::to_string(&failure)
            .unwrap()
            .contains("\"error\":\"boom\""));
    }
}
