//! Shared test harness and platform mocks for Paneru unit and integration tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::missing_panics_doc,
    clippy::missing_errors_doc,
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    clippy::needless_pass_by_value,
    clippy::wildcard_imports,
    clippy::new_without_default,
    clippy::disallowed_methods,
    reason = "test-only harness and mock support module"
)]

pub mod harness;
pub mod mocks;
pub mod property;

pub use crate::events::Event;
pub use crate::manager::Window;
pub use crate::platform::WorkspaceId;
pub use harness::*;
pub use mocks::*;
pub use property::*;

pub const TEST_PROCESS_ID: i32 = 1;
/// The processes of [`MockState::set_finder`].
pub const FINDER: i32 = 751;
pub const INPUT_HELPER: i32 = 752;
pub const TEST_DISPLAY_ID: u32 = 1;
pub const TEST_WORKSPACE_ID: u64 = 2;
pub const TEST_DISPLAY_WIDTH: i32 = 1024;
pub const TEST_DISPLAY_HEIGHT: i32 = 768;
/// Points of a window macOS keeps above the bottom of its display.
pub const TEST_BOTTOM_KEEP: i32 = 32;

pub const EXT_DISPLAY_ID: u32 = 2;
pub const EXT_WORKSPACE_ID: u64 = 20;
pub const EXT_DISPLAY_WIDTH: i32 = 1920;
pub const EXT_DISPLAY_HEIGHT: i32 = 1200;

pub const TEST_MENUBAR_HEIGHT: i32 = 20;
pub const TEST_WINDOW_WIDTH: i32 = 400;
pub const TEST_WINDOW_HEIGHT: i32 = 1000;
