//! CPU governor detection, saving/restoring and installation, plus the HWUI
//! renderer.
//!
//! The I/O scheduler and the Mali GPU governor used to be applied from here as
//! well; both are gone now — the block scheduler is left at whatever the kernel
//! picked and the GPU keeps its own governor.
//!
//! Governor bookkeeping: `initialize` applies the baseline once, `performance`
//! and `eco` save it before switching, and `balanced` puts it back. See
//! [`crate::common::cpugov`].

use crate::common::cpugov;
use crate::common::log::comp;
use crate::cmd::settings::utils::log_info;
use crate::cmd::settings::utils::{getprop, resetprop, setprop};
use crate::cmd::settings::utils::common_chmod as chmod;
use crate::cmd::settings::utils::write_lock;
use std::fs;

/// Governor currently set on cpu0 — the kernel baseline, read fresh from sysfs.
pub(crate) fn current() -> String {
    fs::read_to_string("/sys/devices/system/cpu/cpu0/cpufreq/scaling_governor")
        .unwrap_or_default()
        .trim()
        .to_string()
}

pub(crate) fn setgov(gov: &str) {
    if let Ok(paths) = glob::glob("/sys/devices/system/cpu/cpu*/cpufreq/scaling_governor") {
        for path in paths.flatten() {
            let p_str = path.to_str().unwrap();
            chmod(p_str, 0o644);
            let _ = fs::write(p_str, gov);
            chmod(p_str, 0o444);
        }
    }

    // Lock additional policy paths
    if let Ok(paths) = glob::glob("/sys/devices/system/cpu/cpufreq/policy*/scaling_governor") {
        for path in paths.flatten() {
            let p_str = path.to_str().unwrap();
            chmod(p_str, 0o644);
            let _ = fs::write(p_str, gov);
            chmod(p_str, 0o444);
        }
    }
}

/// Apply `gov` to every policy and log it once.
fn apply(gov: &str, why: &str) {
    setgov(gov);
    log_info(comp::SETTINGS_CPU, &format!("{why} gov={gov}"));
}

/// `balanced` — the kernel baseline.
///
/// `custom_default_cpu_gov` still wins; otherwise the governor saved before the
/// last `performance`/`eco` is put back. On the very first apply after boot
/// nothing is saved yet, so the kernel baseline is adopted and left alone.
pub(crate) fn apply_balanced_governor() {
    let custom = getprop("persist.sys.azenithIntg.custom_default_cpu_gov");
    if !custom.is_empty() {
        apply(&custom, "using custom governor");
        return;
    }

    let saved = cpugov::saved();
    if saved.is_empty() {
        log_info(comp::SETTINGS_CPU, &format!("no governor saved yet, leaving kernel baseline gov={}", current()));
        return;
    }
    apply(&saved, "restoring default governor");
}

/// `performance` — save the baseline first, then switch.
pub(crate) fn apply_performance_governor() {
    apply_profile_governor("persist.sys.azenithIntg.custom_performance_cpu_gov", "performance");
}

/// `eco` — same contract as [`apply_performance_governor`].
pub(crate) fn apply_powersave_governor() {
    apply_profile_governor("persist.sys.azenithIntg.custom_powersave_cpu_gov", "powersave");
}

/// A `performance`/`eco` apply: an explicit `custom_*` property wins untouched.
/// Without one, the governor on cpu0 *right now* is saved, then the mode
/// governor is applied — and that save overwrites whatever the previous mode
/// switch left behind (see [`crate::common::cpugov::save`]).
fn apply_profile_governor(custom_key: &str, mode_gov: &str) {
    let custom = getprop(custom_key);
    if !custom.is_empty() {
        apply(&custom, "using custom governor");
        return;
    }

    let baseline = current();
    cpugov::save(&baseline);
    if !baseline.is_empty() {
        log_info(comp::SETTINGS_CPU, &format!("saved default governor gov={baseline}"));
    }
    apply(mode_gov, "applying mode governor");
}

pub(crate) fn setrender(renderer: &str) {
    if renderer == "default" || renderer.is_empty() {
        setprop("debug.hwui.renderer", "");
        setprop("debug.renderengine.backend", "");
        setprop("debug.hwui.render_thread", "");
        setprop("debug.skia.threaded_mode", "");
        resetprop("ro.hwui.use_vulkan", ""); 
        
        log_info(comp::SETTINGS_RENDERER, &format!("reset to default"));
        return;
    }

    setprop("debug.hwui.renderer", renderer);

    if renderer.contains("threaded") {
        setprop("debug.hwui.render_thread", "true");
        if renderer.contains("skia") {
            setprop("debug.skia.threaded_mode", "true");
        } else {
            setprop("debug.skia.threaded_mode", "false");
        }
    } else {
        setprop("debug.hwui.render_thread", "false");
        setprop("debug.skia.threaded_mode", "false");
    }

    match renderer {
        "skiavk" | "skiavkthreaded" | "vulkan" => {
            setprop("debug.renderengine.backend", "vulkan");
            resetprop("ro.hwui.use_vulkan", "true"); 
        }
        "skiagl" | "skiaglthreaded" | "gles" | "opengl" | "openglthreaded" => {
            setprop("debug.renderengine.backend", "gles");
            resetprop("ro.hwui.use_vulkan", "false");
        }
        "software" => {
            setprop("debug.renderengine.backend", "");
            resetprop("ro.hwui.use_vulkan", "false");
        }
        _ => {
            if renderer.contains("vk") || renderer.contains("vulkan") {
                setprop("debug.renderengine.backend", "vulkan");
                resetprop("ro.hwui.use_vulkan", "true");
            } else if renderer.contains("gl") || renderer.contains("gles") {
                setprop("debug.renderengine.backend", "gles");
                resetprop("ro.hwui.use_vulkan", "false");
            } else {
                setprop("debug.renderengine.backend", "");
            }
        }
    }
    log_info(comp::SETTINGS_RENDERER, &format!("renderer applied renderer={}", renderer));
}

pub(crate) fn init_renderer() {
    let renderer = getprop("persist.sys.azenithConfIntg.renderer");
    
    if renderer.is_empty() || renderer.eq_ignore_ascii_case("default") {
        log_info(comp::SETTINGS_RENDERER, &format!("default renderer, skipping setup"));
        return;
    }
    
    log_info(comp::SETTINGS_RENDERER, &format!("applying renderer renderer={}", renderer));
    setrender(&renderer);
}

// ---------------------------------------------------------------------------
// I/O scheduler + Mali GPU governor (ported from the module's binprofiles).
//
// Resolution is the module's: a profile uses its own `custom_*` property; when
// there is none it falls back to the balanced one and finally to the `default_*`
// value detected at init. That fallback is also the revert path: leaving a
// custom performance/eco profile puts the detected default back.
// ---------------------------------------------------------------------------

const P: &str = "persist.sys.azenithIntg.";

#[derive(Clone, Copy)]
pub(crate) enum IoMaliProfile {
    Balanced,
    Performance,
    Powersave,
}

fn first_prop(keys: &[&str]) -> String {
    for key in keys {
        let v = getprop(&format!("{P}{key}"));
        if !v.is_empty() {
            return v;
        }
    }
    String::new()
}

/// Write `scheduler` to every common block device that exposes one.
pub(crate) fn sets_io(scheduler: &str) {
    for block in ["sda", "sdb", "sdc", "mmcblk0", "mmcblk1"] {
        let path = format!("/sys/block/{block}/queue/scheduler");
        if std::path::Path::new(&path).exists() {
            write_lock(scheduler, &path);
        }
    }
}

/// Write `gov` to every Mali devfreq node (no-op on Adreno/KGSL devices).
pub(crate) fn sets_mali_gov(gov: &str) {
    if let Ok(paths) = glob::glob("/sys/class/devfreq/*.mali/governor") {
        for path in paths.flatten() {
            if let Some(p) = path.to_str() {
                write_lock(gov, p);
            }
        }
    }
}

/// Apply the I/O scheduler and the Mali governor for `profile`. Nothing is
/// written when no property (custom or detected default) resolves.
pub(crate) fn apply_io_and_mali(profile: IoMaliProfile) {
    let (io_keys, mali_keys): (&[&str], &[&str]) = match profile {
        IoMaliProfile::Balanced => (
            &["custom_default_balanced_IO", "default_balanced_IO"],
            &["custom_default_maligpu_gov", "default_maligpu_gov"],
        ),
        IoMaliProfile::Performance => (
            &["custom_performance_IO", "custom_default_balanced_IO", "default_balanced_IO"],
            &["custom_performance_maligpu_gov", "custom_default_maligpu_gov", "default_maligpu_gov"],
        ),
        IoMaliProfile::Powersave => (
            &["custom_powersave_IO", "custom_default_balanced_IO", "default_balanced_IO"],
            &["custom_powersave_maligpu_gov", "custom_default_maligpu_gov", "default_maligpu_gov"],
        ),
    };

    let io = first_prop(io_keys);
    if !io.is_empty() {
        sets_io(&io);
        log_info(comp::SETTINGS_IO, &format!("applying scheduler sched={io}"));
    }

    let mali = first_prop(mali_keys);
    if !mali.is_empty() {
        sets_mali_gov(&mali);
        log_info(comp::SETTINGS_GPU, &format!("applying governor gov={mali}"));
    }
}

/// Detect the kernel's I/O scheduler, publish it as `default_balanced_IO` and
/// seed the per-profile fallbacks the app shows. Runs once from `initialize`.
pub(crate) fn init_io_scheduler() {
    let mut sched_file = String::new();
    for dev in ["mmcblk0", "mmcblk1", "sda", "sdb", "sdc"] {
        let p = format!("/sys/block/{dev}/queue/scheduler");
        if std::path::Path::new(&p).exists() {
            log_info(comp::SETTINGS_IO, &format!("block device detected dev={dev}"));
            sched_file = p;
            break;
        }
    }
    if sched_file.is_empty() {
        log_info(comp::SETTINGS_IO, "no block device with scheduler found");
        return;
    }

    chmod(&sched_file, 0o644);
    let mut default_io = String::new();
    let content = fs::read_to_string(&sched_file).unwrap_or_default();
    if let Some(start) = content.find('[') {
        if let Some(end) = content[start..].find(']') {
            default_io = content[start + 1..start + end].to_string();
        }
    }
    if default_io.is_empty() {
        return;
    }

    // A custom scheduler may already be applied (daemon restart): keep the
    // value detected earlier instead of recording the custom one as default.
    if getprop(&format!("{P}custom_default_balanced_IO")).is_empty()
        || getprop(&format!("{P}default_balanced_IO")).is_empty()
    {
        setprop(&format!("{P}default_balanced_IO"), &default_io);
    }
    log_info(comp::SETTINGS_IO, &format!("default scheduler detected sched={default_io}"));

    for key in ["custom_powersave_IO", "custom_performance_IO"] {
        if getprop(&format!("{P}{key}")).is_empty() {
            setprop(&format!("{P}{key}"), &default_io);
        }
    }

    let using = first_prop(&["custom_default_balanced_IO", "default_balanced_IO"]);
    if !using.is_empty() {
        sets_io(&using);
        log_info(comp::SETTINGS_IO, &format!("using scheduler sched={using}"));
    }
}

/// Same as [`init_io_scheduler`] for the Mali devfreq governor. Silent on
/// devices without a `*.mali` devfreq node (e.g. Adreno).
pub(crate) fn init_maligpu_governor() {
    let mut gov_file = String::new();
    if let Ok(paths) = glob::glob("/sys/class/devfreq/*.mali") {
        for path in paths.flatten() {
            if let Some(p) = path.to_str() {
                gov_file = format!("{p}/governor");
                log_info(comp::SETTINGS_GPU, &format!("mali path detected path={p}"));
                break;
            }
        }
    }
    if gov_file.is_empty() {
        return;
    }

    chmod(&gov_file, 0o644);
    let default_gov = fs::read_to_string(&gov_file).unwrap_or_default().trim().to_string();
    if default_gov.is_empty() {
        return;
    }

    if getprop(&format!("{P}custom_default_maligpu_gov")).is_empty()
        || getprop(&format!("{P}default_maligpu_gov")).is_empty()
    {
        setprop(&format!("{P}default_maligpu_gov"), &default_gov);
    }
    log_info(comp::SETTINGS_GPU, &format!("default governor detected gov={default_gov}"));

    for key in ["custom_powersave_maligpu_gov", "custom_performance_maligpu_gov"] {
        if getprop(&format!("{P}{key}")).is_empty() {
            setprop(&format!("{P}{key}"), &default_gov);
        }
    }

    let using = first_prop(&["custom_default_maligpu_gov", "default_maligpu_gov"]);
    if !using.is_empty() {
        sets_mali_gov(&using);
        log_info(comp::SETTINGS_GPU, &format!("using governor gov={using}"));
    }
}
