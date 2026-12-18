use std::fmt;
use std::fs;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use zbus::Connection;
use zbus::Result;
use zbus::proxy;
use zbus::proxy::CacheProperties;

#[proxy(
    interface = "net.hadess.PowerProfiles",
    default_service = "net.hadess.PowerProfiles",
    default_path = "/net/hadess/PowerProfiles"
)]
trait PowerProfiles {
    #[zbus(property)]
    fn active_profile(&self) -> Result<String>;
}

static POWER_PROFILES_PROXY: Mutex<Option<PowerProfilesProxy<'static>>> = Mutex::new(None);
static RETRIES: AtomicUsize = AtomicUsize::new(0);
const MAX_RETRIES: usize = 10;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum PowerProfile {
    Powersave,
    Balanced { power: bool },
    Performance,
    Unknown,
}

impl fmt::Display for PowerProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PowerProfile::Powersave => "powersave",
            PowerProfile::Balanced { power: true } => "balanced_power",
            PowerProfile::Balanced { power: false } => "balanced_performance",
            PowerProfile::Performance => "performance",
            PowerProfile::Unknown => "unknown",
        }
        .fmt(f)
    }
}

fn lock_proxy_slot() -> std::sync::MutexGuard<'static, Option<PowerProfilesProxy<'static>>> {
    POWER_PROFILES_PROXY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

fn should_probe(retries: usize) -> bool {
    retries < MAX_RETRIES || retries.is_multiple_of(MAX_RETRIES)
}

fn parse_profile(profile: &str) -> PowerProfile {
    match profile {
        "power-saver" => PowerProfile::Powersave,
        "balanced" => PowerProfile::Balanced { power: false },
        "performance" => PowerProfile::Performance,
        _ => PowerProfile::Unknown,
    }
}

fn read_energy_profile() -> PowerProfile {
    let energy_pref_path = "/sys/devices/system/cpu/cpufreq/policy0/energy_performance_preference";
    let scaling_governor_path = "/sys/devices/system/cpu/cpufreq/policy0/scaling_governor";

    fs::read_to_string(energy_pref_path)
        .ok()
        .or_else(|| fs::read_to_string(scaling_governor_path).ok())
        .map(|s| match s.trim_end() {
            "power" | "powersave" => PowerProfile::Powersave,
            "balance_power" => PowerProfile::Balanced { power: true },
            "balance_performance" => PowerProfile::Balanced { power: false },
            "performance" => PowerProfile::Performance,
            _ => PowerProfile::Unknown,
        })
        .unwrap_or(PowerProfile::Unknown)
}

pub fn fetch_power_profile(no_ppd: bool) -> PowerProfile {
    if no_ppd {
        return read_energy_profile();
    }

    let proxy = lock_proxy_slot().clone();
    if let Some(proxy) = proxy {
        return match zbus::block_on(proxy.active_profile()) {
            Ok(profile) => parse_profile(&profile),
            Err(e) => {
                // zbus does not reconnect a dead connection and a cached
                // property can survive a ppd restart. Drop the proxy so the
                // next poll reconnects and asks ppd again.
                log::debug!("failed to fetch the active power profile from ppd: {e}");
                *lock_proxy_slot() = None;
                read_energy_profile()
            }
        };
    }

    // Keep the original cadence for the first MAX_RETRIES connection
    // attempts, then probe at one tenth of the rate. A ppd that starts
    // after the initial burst is still picked up eventually.
    let retries = RETRIES.fetch_add(1, Ordering::Relaxed);
    if !should_probe(retries) {
        return read_energy_profile();
    }

    let proxy = zbus::block_on(async {
        let bus = Connection::system().await?;
        PowerProfilesProxy::builder(&bus)
            .cache_properties(CacheProperties::No)
            .build()
            .await
    });

    match proxy {
        Ok(proxy) => match zbus::block_on(proxy.active_profile()) {
            Ok(profile) => {
                *lock_proxy_slot() = Some(proxy);
                RETRIES.store(0, Ordering::Relaxed);
                parse_profile(&profile)
            }
            Err(e) => {
                log::debug!("failed to communicate with ppd (retry {retries}): {e}");
                read_energy_profile()
            }
        },
        Err(e) => {
            log::debug!("failed to communicate with dbus (retry {retries}): {e}");
            read_energy_profile()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_profiles() {
        assert_eq!(parse_profile("power-saver"), PowerProfile::Powersave);
        assert_eq!(
            parse_profile("balanced"),
            PowerProfile::Balanced { power: false }
        );
        assert_eq!(parse_profile("performance"), PowerProfile::Performance);
        assert_eq!(parse_profile("vendor-custom"), PowerProfile::Unknown);
    }

    #[test]
    fn retry_probe_schedule() {
        for retry in 0..MAX_RETRIES {
            assert!(should_probe(retry));
        }
        assert!(should_probe(MAX_RETRIES));
        for retry in MAX_RETRIES + 1..2 * MAX_RETRIES {
            assert!(!should_probe(retry));
        }
        assert!(should_probe(2 * MAX_RETRIES));
    }
}
