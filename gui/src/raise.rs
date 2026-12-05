//! One window per session, raised when a second launch (the bar's updates
//! pill clicked again) is turned away by `minka-instance`. A Wayland client
//! cannot activate its own window, so the window asks the compositor, which
//! `minka_ipc::raise` does: `workspaces.get`, then `windows.activate` for
//! the window whose app id is [`APP_ID`], unless that window is in front
//! already (focused, not minimised, on the workspace that is shown, and not
//! a tile), which an activate would minimise.

use minka_instance::Instance;
use minka_ipc::raise;
use std::time::Duration;

pub const APP_ID: &str = "minka-syu";

/// How long one raise may take, both requests together. The compositor
/// answers in a few milliseconds; this is for one that is stalled.
const RAISE_WAIT: Duration = Duration::from_secs(2);

/// Raises the window for each launch turned away, on a thread of its own:
/// the IPC round trip can take a while. Unguarded, there are none. A raise
/// that did not bring the window up says why in the log.
pub fn on_turned_away(instance: Instance) {
    let spawned = instance.on_turned_away("minka-syu-raise", || {
        let raised = raise::raise(raise::app_id(APP_ID), RAISE_WAIT);
        if let Some(why) = raise::trouble(&raised, &format!("app id {APP_ID}")) {
            minka_note::note!("minka-syu-gui: {why}");
        }
    });
    if let Err(e) = spawned {
        minka_note::note!("minka-syu-gui: a second launch will not raise this window: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use minka_ipc::raise::Raise;
    use serde_json::{Value, json};

    /// What a raise comes to over a `workspaces.get` result.
    fn chosen(view: &Value) -> Raise {
        raise::choose(view, raise::app_id(APP_ID))
    }

    /// A result with one monitor and one workspace, which is shown or not,
    /// holding another app's window and then MinkaSyu's, which is focused
    /// or not and minimised or not.
    fn view(shown: bool, focused: bool, minimized: bool) -> Value {
        json!({
            "currentMonitor": "eDP-1",
            "monitors": [{ "name": "eDP-1", "workspaces": [{
                "index": 1,
                "active": shown,
                "isTiled": false,
                "windows": [
                    { "id": "7", "appId": "firefox", "title": "Mozilla Firefox",
                      "focused": !focused, "minimized": false },
                    { "id": "9", "appId": APP_ID, "title": "MinkaSyu",
                      "focused": focused, "minimized": minimized },
                ],
            }] }],
        })
    }

    #[test]
    fn the_window_is_found_by_its_app_id_and_activated_unless_it_is_in_front() {
        assert_eq!(
            chosen(&view(true, false, false)),
            Raise::Activate("9".into())
        );
        assert_eq!(
            chosen(&view(true, false, true)),
            Raise::Activate("9".into())
        );
        assert_eq!(chosen(&view(true, true, true)), Raise::Activate("9".into()));
        // In front: an activate would minimise it.
        assert_eq!(chosen(&view(true, true, false)), Raise::InFront);
        assert_eq!(chosen(&json!({ "monitors": [] })), Raise::NoWindow);
    }

    #[test]
    fn a_focused_window_on_a_workspace_that_is_not_shown_is_activated() {
        // The focus stays on the window when the monitor goes to a
        // workspace with nothing on it, and the window is not in front
        // then: until 4/12/2026 it was taken to be, and a second launch
        // showed nothing.
        assert_eq!(
            chosen(&view(false, true, false)),
            Raise::Activate("9".into())
        );
    }
}
