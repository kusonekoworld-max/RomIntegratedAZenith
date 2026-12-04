//! Thermal throttle relaxer, ported from the Magisk module's thermal scripts.
//!
//! Driven by the side-panel switch (`persist.sys.azenithConfIntg.disablethermal`).
//! While the Performance profile is applied and the switch is on, the throttling
//! *governors* are relaxed; Balanced / Eco (or switching it off) put every node
//! back to the exact value it had before.
//!
//! Relaxed:
//!   * kernel thermal zone governor -> `user_space` (zones that offer it)
//!   * Android's framework thermal status (`cmd thermalservice override-status 0`)
//!   * Adreno `throttling` / `thermal_pwrlevel`
//!   * MediaTek EARA thermal, GPU DVFS thermal limit, msm_thermal (nodes that exist)
//!
//! Deliberately NOT touched, whatever the module did: critical / shutdown trip
//! points, battery current limiting, charger limits, the thermal HAL / engine and
//! the temperature readings. Those are what stop a hot battery or SoC from being
//! damaged or from catching fire, and the zone core keeps handling critical trips
//! regardless of the governor.
//!
//! The pre-relax values are kept in `API_DIR/thermal_saved`, tagged with the boot
//! id so a value left over from a previous boot is never written back.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::cmd::settings::utils::{getprop, log_debug, log_error, log_info};
use crate::common::log::comp;
use crate::common::paths::API_DIR;
use crate::common::shell;

const PROP_THERMAL: &str = "persist.sys.azenithConfIntg.disablethermal";
const FRAMEWORK_KEY: &str = "@framework";

struct Node {
    path: &'static str,
    relaxed: &'static str,
    /// Nodes that cannot be read back: written with this value on restore.
    restore: Option<&'static str>,
}

const NODES: &[Node] = &[
    // Adreno (Snapdragon)
    Node { path: "/sys/class/kgsl/kgsl-3d0/throttling", relaxed: "0", restore: None },
    Node { path: "/sys/class/kgsl/kgsl-3d0/thermal_pwrlevel", relaxed: "0", restore: None },
    // MediaTek
    Node { path: "/sys/kernel/eara_thermal/enable", relaxed: "0", restore: None },
    Node {
        path: "/proc/gpufreq/gpufreq_power_limited",
        relaxed: "ignore_thermal_protect 1",
        restore: Some("ignore_thermal_protect 0"),
    },
    // Older Qualcomm kernels
    Node { path: "/sys/module/msm_thermal/parameters/enabled", relaxed: "N", restore: None },
];

pub(crate) fn thermal_wanted() -> bool {
    getprop(PROP_THERMAL) == "1"
}

fn boot_id() -> String {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

fn state_path() -> String {
    format!("{API_DIR}/thermal_saved")
}

/// The values saved by the last relax of *this* boot, or `None` when nothing is relaxed.
fn load_state() -> Option<BTreeMap<String, String>> {
    let raw = fs::read_to_string(state_path()).ok()?;
    let mut lines = raw.lines();
    let boot = boot_id();
    if boot.is_empty() || lines.next()?.trim() != boot {
        let _ = fs::remove_file(state_path());
        return None;
    }
    let mut map = BTreeMap::new();
    for line in lines {
        if let Some((path, value)) = line.split_once('\t') {
            map.insert(path.to_string(), value.to_string());
        }
    }
    Some(map)
}

fn save_state(map: &BTreeMap<String, String>) {
    let boot = boot_id();
    if boot.is_empty() {
        return;
    }
    let mut body = format!("{boot}\n");
    for (path, value) in map {
        body.push_str(&format!("{path}\t{value}\n"));
    }
    let tmp = format!("{}.tmp", state_path());
    if let Err(e) = fs::write(&tmp, body).and_then(|_| fs::rename(&tmp, state_path())) {
        let _ = fs::remove_file(&tmp);
        log_error(comp::SETTINGS_THERMAL, &format!("cannot save thermal state: {e}"));
    }
}

fn write_node(path: &str, value: &str) -> bool {
    match fs::write(path, value) {
        Ok(()) => true,
        Err(e) => {
            log_debug(comp::SETTINGS_THERMAL, &format!("write failed path={path} value={value} err={e}"));
            false
        }
    }
}

/// Relax thermal throttling (idempotent: values saved by an earlier call are kept).
pub(crate) fn thermal_relax() {
    let mut saved = load_state().unwrap_or_default();
    let mut changed = false;
    let mut touched = 0u32;

    // Kernel thermal zone governors
    if let Ok(zones) = glob::glob("/sys/class/thermal/thermal_zone*") {
        for zone in zones.flatten() {
            let available = fs::read_to_string(zone.join("available_policies")).unwrap_or_default();
            if !available.split_whitespace().any(|p| p == "user_space") {
                continue;
            }
            let policy = zone.join("policy");
            let Some(path) = policy.to_str() else { continue };
            let Ok(current) = fs::read_to_string(&policy) else { continue };
            let current = current.trim().to_string();
            if current.is_empty() || current == "user_space" {
                continue;
            }
            if !saved.contains_key(path) {
                saved.insert(path.to_string(), current);
                changed = true;
            }
            if write_node(path, "user_space") {
                touched += 1;
            }
        }
    }

    // Adreno / MediaTek / msm_thermal nodes (only the ones this device has)
    for node in NODES {
        if !Path::new(node.path).exists() {
            continue;
        }
        if !saved.contains_key(node.path) {
            let original = match node.restore {
                Some(fixed) => fixed.to_string(),
                None => match fs::read_to_string(node.path) {
                    Ok(v) => v.trim().to_string(),
                    Err(_) => continue,
                },
            };
            if original.is_empty() || original == node.relaxed {
                continue;
            }
            saved.insert(node.path.to_string(), original);
            changed = true;
        }
        if write_node(node.path, node.relaxed) {
            touched += 1;
        }
    }

    // Android framework thermal status (apps stop throttling themselves)
    if !saved.contains_key(FRAMEWORK_KEY) {
        let _ = shell::system(comp::SETTINGS_THERMAL, "cmd thermalservice override-status 0 >/dev/null 2>&1");
        saved.insert(FRAMEWORK_KEY.to_string(), "1".to_string());
        changed = true;
    }

    if changed {
        save_state(&saved);
    }
    log_info(comp::SETTINGS_THERMAL, &format!("thermal throttling relaxed nodes={touched}"));
}

/// Put everything back. A no-op when nothing was relaxed.
pub(crate) fn thermal_restore() {
    let Some(saved) = load_state() else { return };

    let mut restored = 0u32;
    let mut framework = false;
    for (path, value) in &saved {
        if path == FRAMEWORK_KEY {
            framework = true;
        } else if write_node(path, value) {
            restored += 1;
        }
    }
    if framework {
        let _ = shell::system(comp::SETTINGS_THERMAL, "cmd thermalservice reset >/dev/null 2>&1");
    }
    let _ = fs::remove_file(state_path());
    log_info(comp::SETTINGS_THERMAL, &format!("thermal throttling restored nodes={restored}"));
}
