//! StatusNotifierItem. ksni runs the D-Bus connection as a task on the tokio
//! runtime that spawned it; this module builds the item and forwards clicks to
//! the registered callbacks.

use ksni::menu::StandardItem;
use ksni::{MenuItem, Status, ToolTip};

use crate::Callbacks;

const ICON_NAME: &str = "net.nullsum.JelliumDesktop";
const TITLE: &str = "Jellium Desktop";

pub(crate) struct JelliumTray {
    pub(crate) callbacks: Callbacks,
}

impl ksni::Tray for JelliumTray {
    fn id(&self) -> String {
        ICON_NAME.into()
    }

    fn title(&self) -> String {
        TITLE.into()
    }

    fn icon_name(&self) -> String {
        ICON_NAME.into()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: ICON_NAME.into(),
            title: TITLE.into(),
            description: String::new(),
            icon_pixmap: Vec::new(),
        }
    }

    /// Left click.
    fn activate(&mut self, _x: i32, _y: i32) {
        (self.callbacks.activate)(ksni::current_xdg_activation_token());
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "Open Jellium Desktop".into(),
                activate: Box::new(|this: &mut Self| {
                    (this.callbacks.show)(ksni::current_xdg_activation_token())
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "Quit".into(),
                activate: Box::new(|this: &mut Self| (this.callbacks.quit)()),
                ..Default::default()
            }
            .into(),
        ]
    }
}
