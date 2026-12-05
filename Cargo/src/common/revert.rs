//! Undo journal for everything AZenith writes to sysfs/procfs.
//!
//! The first time a node is written or chmod'ed, its value and mode are
//! remembered here. [`restore_all`] puts them back when the daemon is stopped
//! (see `daemon::shutdown`), and starts again every init service the tweaks
//! stopped (thermal engine/HAL, loggers).
//!
//! Only single-token values are journaled (a frequency, a governor name, `0`/`1`,
//! `step_wise`, ...). Nodes that print lists or flags (`[mq-deadline] none`,
//! `sched_features`) are skipped on purpose: what they print is not a string
//! they accept back. Properties are not journaled either.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

use crate::common::log::{comp, info};

struct Saved {
    mode: Option<u32>,
    value: Option<String>,
    value_read: bool,
}

struct Journal {
    nodes: BTreeMap<String, Saved>,
    services: Vec<String>,
}

static JOURNAL: Mutex<Journal> = Mutex::new(Journal { nodes: BTreeMap::new(), services: Vec::new() });
static REVERTING: AtomicBool = AtomicBool::new(false);

fn journal() -> MutexGuard<'static, Journal> {
    JOURNAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn mode_of(path: &str) -> Option<u32> {
    fs::metadata(path).ok().map(|m| m.permissions().mode() & 0o7777)
}

fn set_mode(path: &str, mode: u32) {
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

fn read_value(path: &str) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let v = raw.trim();
    if v.is_empty() || v.len() > 64 || v.contains(char::is_whitespace) || v.contains('[') {
        return None;
    }
    Some(v.to_string())
}

/// True once the daemon started putting things back: later writes are refused
/// so a late profile apply cannot undo the restore.
pub(crate) fn is_reverting() -> bool {
    REVERTING.load(Ordering::SeqCst)
}

/// Remember value + mode of `path` before its first write.
pub(crate) fn note_write(path: &str) {
    let mut j = journal();
    let saved = j
        .nodes
        .entry(path.to_string())
        .or_insert_with(|| Saved { mode: mode_of(path), value: None, value_read: false });
    if !saved.value_read {
        saved.value_read = true;
        saved.value = read_value(path);
    }
}

/// Remember the mode of `path` before its first chmod.
pub(crate) fn note_chmod(path: &str) {
    let mut j = journal();
    j.nodes
        .entry(path.to_string())
        .or_insert_with(|| Saved { mode: mode_of(path), value: None, value_read: false });
}

/// Remember an init service the tweaks stopped, so it can be started again.
pub(crate) fn note_stopped_service(name: &str) {
    let mut j = journal();
    if !j.services.iter().any(|s| s == name) {
        j.services.push(name.to_string());
    }
}

type NodeRow = (String, Option<u32>, Option<String>);

/// Write the journaled values/modes back. Only nodes that differ from the
/// saved state are touched, so a repeated call is cheap.
fn put_back(nodes: &[NodeRow]) -> (u32, u32) {
    let mut values = 0u32;
    let mut modes = 0u32;
    for (path, mode, value) in nodes {
        if !Path::new(path).exists() {
            continue;
        }
        if let Some(value) = value {
            if read_value(path).as_deref() != Some(value.as_str()) {
                set_mode(path, 0o644);
                if fs::write(path, value).is_ok() {
                    values += 1;
                }
            }
        }
        if let Some(mode) = mode {
            if mode_of(path) != Some(*mode) {
                set_mode(path, *mode);
                modes += 1;
            }
        }
    }
    (values, modes)
}

/// Start the stopped services again; reset the framework thermal override when
/// any were stopped (or when `force_reset` is set).
fn restart(services: &[String], force_reset: bool) {
    for svc in services.iter().rev() {
        let _ = Command::new("start").arg(svc).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    if force_reset || !services.is_empty() {
        let _ = Command::new("cmd")
            .args(["thermalservice", "reset"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Stock mode: put every journaled node back to what it held before AZenith
/// touched it, but keep running and keep the journal, so the next profile can
/// change the nodes again and the next restore still knows the stock values.
pub(crate) fn restore_stock() {
    if is_reverting() {
        return;
    }
    let (nodes, services): (Vec<NodeRow>, Vec<String>) = {
        let mut j = journal();
        let rows = j.nodes.iter().map(|(p, s)| (p.clone(), s.mode, s.value.clone())).collect();
        (rows, std::mem::take(&mut j.services))
    };
    let (values, modes) = put_back(&nodes);
    restart(&services, false);
    info!(comp::COMMON_FS, "stock restored values={values} modes={modes} services={}", services.len());
}

/// Final revert on stop: like [`restore_stock`], then the journal is emptied and
/// further writes are refused. Runs once; later calls do nothing.
pub(crate) fn restore_all() {
    if REVERTING.swap(true, Ordering::SeqCst) {
        return;
    }
    let (nodes, services): (Vec<NodeRow>, Vec<String>) = {
        let mut j = journal();
        let taken = std::mem::take(&mut j.nodes);
        let rows = taken.into_iter().map(|(p, s)| (p, s.mode, s.value)).collect();
        (rows, std::mem::take(&mut j.services))
    };
    let (values, modes) = put_back(&nodes);
    restart(&services, true);
    info!(comp::COMMON_FS, "reverted values={values} modes={modes} services={}", services.len());
}
