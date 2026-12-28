//! Core Paneru window-manager daemon engine library (`rlib` only).

#![allow(
    clippy::needless_pass_by_value,
    reason = "Bevy system and mlua callback signatures are by-value by contract"
)]
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    reason = "internal publish=false daemon crate extracted from src/main.rs"
)]

use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::Duration;

use tracing::{info, warn};

pub mod accessibility_prompt;
pub mod client;
pub mod commands;
pub mod config;
pub mod cover_screen;
pub mod ecs;
pub mod errors;
pub mod events;
#[cfg(feature = "lua")]
pub mod lua;
pub mod manager;
pub mod menubar;
pub mod miri_ax_probe;
pub mod overlay;
pub mod overview_screen;
pub mod parent_watch;
pub mod pasteboard;
pub mod platform;
pub mod reader;
pub mod slice_screen;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
pub mod util;

#[cfg(test)]
pub(crate) use test_support as tests;

#[doc(hidden)]
pub use bevy;
pub use paneru_types::types;

/// `true` when `paneru-engine` was compiled with the `test-support` feature
/// (which substitutes fake clipboard, test keymap, and test platform stubs).
pub const TEST_SUPPORT: bool = cfg!(feature = "test-support");

/// Waits while `locked` says the screen is locked, as it is when the service
/// restarts behind the lock screen: a scan then finds no windows, nothing scans
/// again on unlock, and the session restore, matching none, would leave the
/// saved layout to be overwritten by an empty one. `false` if asked to quit.
pub fn wait_for_unlock(
    receiver: &Receiver<events::Event>,
    locked: impl Fn() -> bool,
    poll: Duration,
) -> bool {
    if !locked() {
        return true;
    }
    info!("The screen is locked: waiting for it to be unlocked before finding windows.");
    while locked() {
        match receiver.recv_timeout(poll) {
            Ok(
                events::Event::Exit
                | events::Event::Command {
                    command: commands::Command::Quit,
                },
            )
            | Err(RecvTimeoutError::Disconnected) => return false,
            Ok(event) => warn!(?event, "ignoring event while the screen is locked"),
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
    info!("The screen is unlocked.");
    true
}
