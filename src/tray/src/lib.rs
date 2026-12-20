//! System-tray presence (`StatusNotifierItem`) and the window-visibility
//! policy it drives.

#![cfg(target_os = "linux")]

mod item;
pub mod policy;

use ksni::TrayMethods;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Request {
    Activate(Option<String>),
    Show(Option<String>),
    Quit,
}

/// A registered status notifier item. It stays on the bus until [`Tray::stop`].
pub struct Tray(ksni::Handle<item::JelliumTray>);

/// Registers the item on the calling tokio runtime.
///
/// # Errors
/// Fails when no `StatusNotifierWatcher` is on the bus. The caller must then
/// keep the window reachable.
pub async fn start(
    on_request: impl Fn(Request) + Send + Sync + 'static,
) -> Result<Tray, ksni::Error> {
    let item = item::JelliumTray {
        on_request: Box::new(on_request),
    };
    item.spawn().await.map(Tray)
}

impl Tray {
    pub async fn stop(self) {
        self.0.shutdown().await;
    }
}
