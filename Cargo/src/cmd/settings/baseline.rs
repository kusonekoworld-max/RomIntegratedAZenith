//! Kernel baseline snapshot, taken once at boot before anything is tuned.
//!
//! The daemon's contract with the ROM is: no tweak until a game opens, and a
//! full revert when it closes. The revert journal ([`crate::common::revert`])
//! only remembers nodes this process actually wrote, so a first game session
//! would revert to whatever the kernel had *after* the daemon started writing
//! and a boot-time apply would leave the phone tuned while idle. Capturing the
//! stock values here, before any profile runs, gives `restore_stock` a clean
//! baseline to put back on game exit and on daemon stop.

use std::collections::BTreeMap;
use std::sync::Mutex;

use crate::common::log::{comp, info};

/// Every node the profile engine can touch on this SoC. The list is the union
/// of the writes in `cmd/settings/profiles/*` and `cmd/settings/chipsets/*`:
/// reading a node that does not exist is a no-op, so over-reading is safe.
const NODES: &[&str] = &[
    // common (profiles/common.rs, apply_common_tweaks)
    "/proc/sys/vm/vfs_cache_pressure",
    "/sys/module/workqueue/parameters/power_efficient",
    "/sys/devices/system/cpu/eas/enable",
    "/proc/sys/kernel/split_lock_mitigate",
    "/sys/module/battery_saver/parameters/enabled",
    // CPU governor + frequencies (utils/governor.rs, utils/freq.rs)
    "/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor",
    // chipset: snapdragon (chipsets/snapdragon.rs)
    "/sys/class/kgsl/kgsl-3d0/devfreq/min_freq",
    "/sys/class/kgsl/kgsl-3d0/devfreq/max_freq",
    "/sys/class/kgsl/kgsl-3d0/min_pwrlevel",
    "/sys/class/kgsl/kgsl-3d0/max_pwrlevel",
    "/sys/class/kgsl/kgsl-3d0/devfreq/adrenoboost",
    // chipset: mediatek (chipsets/mediatek.rs)
    "/proc/ppm/limit",
    // chipset: exynos / unisoc / tensor
    "/sys/kernel/gpu/gpu_min_clock",
    "/sys/kernel/gpu/gpu_max_clock",
    "/sys/kernel/gpu/governor",
];

/// schedtune nodes are per-group; expand the pattern at capture time.
fn stune_nodes() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(paths) = glob::glob("/dev/stune/*/schedtune.boost") {
        for path in paths.flatten() {
            let p = path.display().to_string();
            out.push(p.clone());
            out.push(p.replace("schedtune.boost", "schedtune.sched_boost_enabled"));
            out.push(p.replace("schedtune.boost", "schedtune.prefer_idle"));
            out.push(p.replace("schedtune.boost", "schedtune.colocate"));
        }
    }
    out
}

/// devfreq governors and bus DCVS bounds, snapdragon layout.
fn devfreq_nodes() -> Vec<String> {
    let mut out = Vec::new();
    const PATTERNS: [&str; 5] = [
        "/*cpu-ddr-latfloor*",
        "/*cpu*-lat",
        "/*cpu-cpu-ddr-bw",
        "/*cpu-cpu-llcc-bw",
        "/*gubw*",
    ];
    for pattern in PATTERNS {
        if let Ok(paths) = glob::glob(&format!("/sys/class/devfreq{pattern}/governor")) {
            for path in paths.flatten() {
                out.push(path.display().to_string());
            }
        }
    }
    for bus in ["LLCC", "L3", "DDR", "DDRQOS"] {
        let base = format!("/sys/devices/system/cpu/cpu/bus_dcvs/{bus}");
        if let Ok(paths) = glob::glob(&format!("{base}/*/max_freq")) {
            for path in paths.flatten() {
                out.push(path.display().to_string());
            }
        }
        if let Ok(paths) = glob::glob(&format!("{base}/*/min_freq")) {
            for path in paths.flatten() {
                out.push(path.display().to_string());
            }
        }
    }
    out
}

/// Per-policy CPU frequency bounds.
fn cpufreq_nodes() -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(paths) = glob::glob("/sys/devices/system/cpu/*/cpufreq/scaling_max_freq") {
        for path in paths.flatten() {
            out.push(path.display().to_string());
        }
    }
    if let Ok(paths) = glob::glob("/sys/devices/system/cpu/*/cpufreq/scaling_min_freq") {
        for path in paths.flatten() {
            out.push(path.display().to_string());
        }
    }
    out
}

fn snapshot() -> BTreeMap<String, Option<String>> {
    let mut nodes: Vec<String> = NODES.iter().map(|s| s.to_string()).collect();
    nodes.extend(stune_nodes());
    nodes.extend(devfreq_nodes());
    nodes.extend(cpufreq_nodes());
    nodes.sort();
    nodes.dedup();

    let mut map = BTreeMap::new();
    for path in nodes {
        let value = std::fs::read_to_string(&path).ok().map(|v| v.trim().to_string());
        if let Some(value) = value {
            map.insert(path, Some(value));
        }
    }
    map
}

static BASELINE: Mutex<Option<BTreeMap<String, Option<String>>>> = Mutex::new(None);

/// Read the stock values of every tunable node. Idempotent: the first call
/// wins, later calls are no-ops, so a re-capture cannot overwrite the baseline
/// with already-tuned values.
pub(crate) fn capture() {
    let mut guard = BASELINE.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    let map = snapshot();
    let count = map.len();
    *guard = Some(map);
    info!(comp::SETTINGS_PROFILE, "baseline captured nodes={count}");
}

/// Put the stock values back. Called on game exit and on daemon stop; the
/// per-session revert journal still runs first, this is the safety net that
/// makes "revert fully" hold even for a node the journal missed.
pub(crate) fn restore() {
    let Some(map) = BASELINE.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
        return;
    };
    let mut restored = 0;
    for (path, value) in &map {
        let Some(want) = value else { continue };
        let Ok(current) = std::fs::read_to_string(path) else { continue };
        if current.trim() == want {
            continue;
        }
        let _ = crate::common::fs::chmod(path, 0o644);
        if std::fs::write(path, want).is_ok() {
            restored += 1;
        }
        let _ = crate::common::fs::chmod(path, 0o444);
    }
    info!(comp::SETTINGS_PROFILE, "baseline restored nodes={restored}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_bounded() {
        // The capture must not walk an unbounded sysfs tree; the fixed list
        // plus the globs below are the whole read set.
        let map = snapshot();
        assert!(map.len() < 512);
    }
}
