//! Battery + RAM telemetry for adaptive capture (ECO mode).
//!
//! The deck polls this every few seconds and runs the pure `powerPolicy`
//! (TypeScript) over it: on battery or under memory pressure the rolling
//! buffer shrinks live, so YAScreenClipper disappears from the system's radar
//! exactly when it matters. Telemetry is local and ephemeral —
//! nothing is stored or sent anywhere.

use serde::Serialize;

/// A point-in-time snapshot of the machine's power / memory state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PowerState {
    /// True when running on battery (DC power).
    pub on_battery: bool,
    /// 0-100 remaining battery (100 when on AC or unknown).
    pub battery_percent: u8,
    /// Available physical memory in bytes.
    pub available_ram_bytes: u64,
    /// Total physical memory in bytes.
    pub total_ram_bytes: u64,
}

pub fn read_power_state() -> Result<PowerState, String> {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

        let mut sps = SYSTEM_POWER_STATUS::default();
        unsafe {
            GetSystemPowerStatus(&mut sps).map_err(|e| format!("GetSystemPowerStatus: {e}"))?;
        }
        let on_battery = sps.ACLineStatus == 0;
        let battery_percent = if sps.BatteryLifePercent == 255 {
            100
        } else {
            sps.BatteryLifePercent.min(100)
        };

        let mut mem = MEMORYSTATUSEX::default();
        mem.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        unsafe {
            GlobalMemoryStatusEx(&mut mem).map_err(|e| format!("GlobalMemoryStatusEx: {e}"))?;
        }
        Ok(PowerState {
            on_battery,
            battery_percent,
            available_ram_bytes: mem.ullAvailPhys,
            total_ram_bytes: mem.ullTotalPhys,
        })
    }
    #[cfg(target_os = "macos")]
    {
        let mut on_battery = 0i32;
        let mut battery_pct = 100i32;
        let mut avail_ram = 0u64;
        let mut total_ram = 0u64;
        unsafe {
            crate::platform::macos::ysc_read_power_state(
                &mut on_battery,
                &mut battery_pct,
                &mut avail_ram,
                &mut total_ram,
            );
        }
        Ok(PowerState {
            on_battery: on_battery != 0,
            battery_percent: battery_pct.clamp(0, 100) as u8,
            available_ram_bytes: avail_ram,
            total_ram_bytes: total_ram,
        })
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let mut on_battery = false;
        let mut battery_percent = 100u8;
        if let Ok(entries) = std::fs::read_dir("/sys/class/power_supply") {
            for entry in entries.flatten() {
                let p = entry.path();
                let kind = std::fs::read_to_string(p.join("type")).unwrap_or_default();
                if kind.trim() == "Battery" {
                    let status = std::fs::read_to_string(p.join("status")).unwrap_or_default();
                    if status.trim() == "Discharging" {
                        on_battery = true;
                    }
                    if let Ok(cap) = std::fs::read_to_string(p.join("capacity")) {
                        if let Ok(pct) = cap.trim().parse::<u8>() {
                            battery_percent = pct.min(100);
                        }
                    }
                }
            }
        }
        let mut total_kb = 0u64;
        let mut avail_kb = 0u64;
        if let Ok(meminfo) = std::fs::read_to_string("/proc/meminfo") {
            for line in meminfo.lines() {
                if let Some(rest) = line.strip_prefix("MemTotal:") {
                    total_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
                    avail_kb = rest
                        .split_whitespace()
                        .next()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0);
                }
            }
        }
        Ok(PowerState {
            on_battery,
            battery_percent,
            available_ram_bytes: avail_kb * 1024,
            total_ram_bytes: total_kb * 1024,
        })
    }
}
