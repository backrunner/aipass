//! One exclusion boundary for native Agent requests, startup and replacement.
pub mod agent;
pub mod instance;

use anyhow::{bail, Result};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, RwLock, RwLockReadGuard,
};

pub trait Services: Send + Sync + 'static {
    fn proxy_running(&self) -> Result<bool>;
    fn suspend(&self) -> Result<()>;
    fn stop(&self) -> Result<()>;
    fn restore(&self) -> Result<()>;
}

#[derive(Default)]
pub struct Gate {
    requested: AtomicBool,
    retired: AtomicBool,
    registration: RwLock<()>,
    operations: RwLock<()>,
}

impl Gate {
    pub fn enter(&self) -> Result<RwLockReadGuard<'_, ()>> {
        if self.requested.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire) {
            bail!("native runtime is suspended");
        }
        let guard = self
            .operations
            .try_read()
            .map_err(|_| anyhow::anyhow!("native runtime is suspended"))?;
        if self.requested.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire) {
            bail!("native runtime is suspended");
        }
        Ok(guard)
    }
    /// Guard supervisor registration separately from Agent readiness polls so
    /// an explicit desktop quit never stalls behind a slow initial cloud sync.
    pub fn register(&self) -> Result<RwLockReadGuard<'_, ()>> {
        if self.requested.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire) {
            bail!("native runtime is suspended");
        }
        let guard = self
            .registration
            .try_read()
            .map_err(|_| anyhow::anyhow!("native runtime is suspended"))?;
        if self.requested.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire) {
            bail!("native runtime is suspended");
        }
        Ok(guard)
    }
    /// Drain supervisor registration before a user quit without waiting for an
    /// in-flight Agent sync poll or stopping the resident Agent.
    pub fn retire_registration_with(&self, operation: impl FnOnce() -> Result<()>) -> Result<()> {
        ensure_not_requested(self)?;
        let result = (|| {
            let _registration = self
                .registration
                .write()
                .map_err(|_| anyhow::anyhow!("runtime lock poisoned"))?;
            operation()?;
            self.retired.store(true, Ordering::Release);
            Ok(())
        })();
        self.requested.store(false, Ordering::Release);
        result
    }
    /// Drain all requests and registrations before fixture teardown.
    pub fn retire_with(&self, operation: impl FnOnce() -> Result<()>) -> Result<()> {
        ensure_not_requested(self)?;
        let result = (|| {
            let _operations = self
                .operations
                .write()
                .map_err(|_| anyhow::anyhow!("runtime lock poisoned"))?;
            let _registration = self
                .registration
                .write()
                .map_err(|_| anyhow::anyhow!("runtime lock poisoned"))?;
            operation()?;
            self.retired.store(true, Ordering::Release);
            Ok(())
        })();
        self.requested.store(false, Ordering::Release);
        result
    }
    pub fn suspended(&self) -> bool {
        self.requested.load(Ordering::Acquire) || self.retired.load(Ordering::Acquire)
    }
}

fn ensure_not_requested(gate: &Gate) -> Result<()> {
    if gate.requested.swap(true, Ordering::AcqRel) || gate.retired.load(Ordering::Acquire) {
        bail!("native runtime is suspended");
    }
    Ok(())
}

pub struct Runtime {
    gate: Arc<Gate>,
    services: Box<dyn Services>,
}

impl Runtime {
    pub fn new(gate: Arc<Gate>, services: impl Services) -> Self {
        Self {
            gate,
            services: Box::new(services),
        }
    }
    pub fn gate(&self) -> Arc<Gate> {
        self.gate.clone()
    }
    pub fn proxy_running(&self) -> Result<bool> {
        let _guard = self.gate.enter()?;
        self.services.proxy_running()
    }

    /// Return false when fresh proxy state requires confirmation. The operation
    /// closure is called only after all old requests/startups drain and shutdown succeeds.
    pub fn install(
        &self,
        allow_disconnect: bool,
        operation: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        self.install_when(allow_disconnect, || true, || Ok(()), operation)
    }

    pub fn install_when(
        &self,
        allow_disconnect: bool,
        authorized: impl Fn() -> bool,
        prepare: impl FnOnce() -> Result<()>,
        operation: impl FnOnce() -> Result<()>,
    ) -> Result<bool> {
        if self.gate.requested.swap(true, Ordering::AcqRel) {
            bail!("update_busy");
        }
        struct Reset<'a>(&'a AtomicBool);
        impl Drop for Reset<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _reset = Reset(&self.gate.requested);
        let _guard = self
            .gate
            .operations
            .write()
            .map_err(|_| anyhow::anyhow!("native runtime lock poisoned"))?;
        let _registration = self
            .gate
            .registration
            .write()
            .map_err(|_| anyhow::anyhow!("native runtime lock poisoned"))?;
        if self.gate.retired.load(Ordering::Acquire) {
            bail!("native runtime already retired");
        }
        anyhow::ensure!(authorized(), "update confirmation expired");
        if self.services.proxy_running()? && !allow_disconnect {
            return Ok(false);
        }
        // Complete fallible cache housekeeping under the exclusive gate, after
        // consent but before interrupting the Agent or clipboard. A cache ACL
        // failure must leave the running services untouched.
        prepare()?;
        anyhow::ensure!(authorized(), "update confirmation expired");
        aipass_desktop_platform::clipboard::clear_now().map_err(anyhow::Error::msg)?;
        let result = self
            .services
            .suspend()
            .and_then(|()| self.services.stop())
            .and_then(|()| operation());
        match result {
            Ok(()) => {
                // Do not let the old desktop's final status poll restart its Agent.
                self.gate.retired.store(true, Ordering::Release);
                Ok(true)
            }
            Err(error) => {
                if let Err(recovery) = self.services.restore() {
                    self.gate.retired.store(true, Ordering::Release);
                    bail!("{error:#}; runtime recovery failed: {recovery:#}");
                }
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests;
