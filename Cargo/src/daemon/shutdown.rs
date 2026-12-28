//! Clean stop: `stop vendor.azenith-service` (and the shutdown sequence) send
//! SIGTERM. Instead of dying with every tweak still applied, the daemon puts
//! back what it changed ([`crate::common::revert`]) and then exits.
//!
//! Must be called from `main` before any other thread exists: the termination
//! signals are blocked in the calling thread, every thread created afterwards
//! inherits that mask, and one dedicated thread waits for them.

use crate::common::log::{comp, info, warn};

pub(crate) fn install() {
    let set = unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        set
    };

    let spawned = std::thread::Builder::new().name("azenith-shutdown".into()).spawn(move || {
        let mut sig: libc::c_int = 0;
        if unsafe { libc::sigwait(&set, &mut sig) } != 0 {
            return;
        }
        info!(comp::DAEMON, "signal {sig}: reverting changes before exit");
        crate::common::revert::restore_all();
        crate::cmd::settings::baseline::restore();
        info!(comp::DAEMON, "reverted, exiting");
        std::process::exit(0);
    });
    if let Err(e) = spawned {
        warn!(comp::DAEMON, "cannot start shutdown thread: {e} (changes will not be reverted on stop)");
    }
}
