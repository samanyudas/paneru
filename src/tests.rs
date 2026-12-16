mod app_quit;
mod arch_invariants;
mod column_moves;
mod consume_expel;
mod crossing_focus;
mod display;
mod drag;
mod harness;
mod interaction;
mod launch;
mod maximize;
mod mission_control;
mod mocks;
mod mouse_focus;
mod mouse_warp;
mod new_window_width;
mod next_display;
mod pacing;
mod perf_budget;
mod property_invariants;
mod reconnect;
mod session_restore;
mod settling;
mod shared_edge;
mod side_by_side;
mod slice_input;
mod slice_photos;
mod slide_ease;
mod stacks;
mod state;
mod strip_cover;
mod tabbed_display;
mod tabs;
mod tiling;
mod virtual_workspaces;
mod window_writes;

pub(crate) use crate::events::Event;
pub(crate) use crate::manager::Window;
pub(crate) use crate::platform::WorkspaceId;
pub(crate) use harness::*;
pub(crate) use mocks::*;

pub(crate) const TEST_PROCESS_ID: i32 = 1;
pub(crate) const TEST_DISPLAY_ID: u32 = 1;
pub(crate) const TEST_WORKSPACE_ID: u64 = 2;
pub(crate) const TEST_DISPLAY_WIDTH: i32 = 1024;
pub(crate) const TEST_DISPLAY_HEIGHT: i32 = 768;

pub(crate) const EXT_DISPLAY_ID: u32 = 2;
pub(crate) const EXT_WORKSPACE_ID: u64 = 20;
pub(crate) const EXT_DISPLAY_WIDTH: i32 = 1920;
pub(crate) const EXT_DISPLAY_HEIGHT: i32 = 1200;

pub(crate) const TEST_MENUBAR_HEIGHT: i32 = 20;
pub(crate) const TEST_WINDOW_WIDTH: i32 = 400;
pub(crate) const TEST_WINDOW_HEIGHT: i32 = 1000;

#[test]
fn showmenu_is_a_direct_subcommand() {
    use clap::Parser;

    let cli = crate::Paneru::try_parse_from(["paneru", "showmenu"]).unwrap();
    assert!(matches!(cli.subcmd, Some(crate::SubCmd::ShowMenu)));
    assert!(crate::Paneru::try_parse_from(["paneru", "showmenu", "extra"]).is_err());
}
