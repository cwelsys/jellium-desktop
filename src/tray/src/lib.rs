//! System-tray presence (`StatusNotifierItem`) and the window-visibility
//! policy it drives.

#![cfg(target_os = "linux")]

mod item;
pub mod policy;

use ksni::TrayMethods;

/// Function pointers rather than a trait so this crate takes no dependency on
/// the binary crate.
#[derive(Clone, Copy)]
pub struct Callbacks {
    pub activate: fn(Option<String>),
    pub show: fn(Option<String>),
    pub quit: fn(),
    pub available: fn(bool),
}

/// A registered status notifier item. It stays on the bus until [`Tray::stop`].
pub struct Tray(ksni::Handle<item::JelliumTray>);

/// Registers the item on the calling tokio runtime. `None`, and a false
/// through `callbacks.available`, means no `StatusNotifierWatcher` is on the bus
/// and the caller must keep the window reachable.
pub async fn start(callbacks: Callbacks) -> Option<Tray> {
    match (item::JelliumTray { callbacks }).spawn().await {
        Ok(handle) => {
            (callbacks.available)(true);
            tracing::info!(target: "Tray", "status notifier item registered");
            Some(Tray(handle))
        }
        Err(e) => {
            (callbacks.available)(false);
            tracing::warn!(target: "Tray", "no system tray: {e}");
            None
        }
    }
}

impl Tray {
    pub async fn stop(self) {
        self.0.shutdown().await;
    }
}
