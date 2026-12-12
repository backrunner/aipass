//! Coordinate desktop-owned agent startup with bundle replacement.
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

pub(crate) static RUNTIME: RuntimeLifecycle = RuntimeLifecycle::new();

pub(crate) struct RuntimeLifecycle {
    // Only registration can re-arm a tray supervisor. Agent readiness may
    // wait for vault sync and only needs to block bundle replacement.
    quitting: RwLock<bool>,
    readiness: RwLock<()>,
}

impl RuntimeLifecycle {
    const fn new() -> Self {
        Self {
            quitting: RwLock::new(false),
            readiness: RwLock::new(()),
        }
    }

    pub(crate) fn agent(&self) -> Result<RwLockReadGuard<'_, ()>, String> {
        let guard = self
            .readiness
            .try_read()
            .map_err(|_| "AIPass runtime is suspended".to_string())?;
        // The resident Agent launches with tray creation suppressed.
        drop(self.register()?);
        Ok(guard)
    }

    pub(crate) fn register(&self) -> Result<RwLockReadGuard<'_, bool>, String> {
        // A status poll must never block the native event loop behind an
        // installer that needs that loop to restart the application.
        let guard = self
            .quitting
            .try_read()
            .map_err(|_| "AIPass runtime is suspended".to_string())?;
        if *guard {
            return Err("AIPass is quitting".into());
        }
        Ok(guard)
    }

    pub(crate) fn update(
        &self,
    ) -> Result<(RwLockWriteGuard<'_, ()>, RwLockWriteGuard<'_, bool>), String> {
        // Acquire in the same order as agent(). No registration guard may
        // be held across an Agent probe.
        let probes = self
            .readiness
            .write()
            .map_err(|_| "AIPass runtime lifecycle lock is poisoned".to_string())?;
        Ok((probes, self.exclusive()?))
    }

    fn exclusive(&self) -> Result<RwLockWriteGuard<'_, bool>, String> {
        let guard = self
            .quitting
            .write()
            .map_err(|_| "AIPass runtime lifecycle lock is poisoned".to_string())?;
        if *guard {
            return Err("AIPass is quitting".into());
        }
        Ok(guard)
    }

    pub(crate) fn quit(&self) -> Result<RwLockWriteGuard<'_, bool>, String> {
        let mut guard = self.exclusive()?;
        *guard = true;
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;

    #[test]
    fn update_waits_for_existing_startup_and_rejects_watchdog_restarts() {
        let lifecycle = Arc::new(RuntimeLifecycle::new());
        let starting = lifecycle.agent().unwrap();
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let worker = lifecycle.clone();
        let updating = std::thread::spawn(move || {
            let _guard = worker.update().unwrap();
            entered.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        assert!(entered_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(starting);
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(lifecycle.register().is_err());
        assert!(lifecycle.agent().is_err());
        release.send(()).unwrap();
        updating.join().unwrap();
        // Failed installs release the guard before restoring normal startup.
        assert!(lifecycle.register().is_ok());
    }

    #[test]
    fn quit_does_not_wait_for_a_blocked_agent_poll() {
        let lifecycle = Arc::new(RuntimeLifecycle::new());
        let poll = lifecycle.agent().unwrap();
        let (done, received) = mpsc::channel();
        let worker = lifecycle.clone();
        let quitting = std::thread::spawn(move || {
            drop(worker.quit().unwrap());
            done.send(()).unwrap();
        });
        received.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(lifecycle.register().is_err());
        drop(poll);
        quitting.join().unwrap();
        assert!(lifecycle.agent().is_err());
        assert!(lifecycle.update().is_err());
    }

    #[test]
    fn failed_quit_allows_repair_and_retry() {
        let lifecycle = RuntimeLifecycle::new();
        *lifecycle.quit().unwrap() = false;
        assert!(lifecycle.agent().is_ok());
        assert!(lifecycle.register().is_ok());
        assert!(lifecycle.quit().is_ok());
    }

    #[test]
    fn quit_drains_registration_and_permanently_rejects_repairs_and_watchdogs() {
        let lifecycle = Arc::new(RuntimeLifecycle::new());
        let starting = lifecycle.register().unwrap();
        let (stopped, stopped_rx) = mpsc::channel();
        let worker = lifecycle.clone();
        let quitting = std::thread::spawn(move || {
            drop(worker.quit().unwrap());
            stopped.send(()).unwrap();
        });
        assert!(stopped_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(starting);
        stopped_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        quitting.join().unwrap();
        assert!(lifecycle.register().is_err());
        assert!(lifecycle.agent().is_err());
        assert!(lifecycle.update().is_err());
    }
}
