use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use clap::{Parser, Subcommand};
use tracing::{error, warn};
use tracing_subscriber::{EnvFilter, fmt, prelude::*};

use paneru::types;
use paneru_engine::accessibility_prompt::{
    handle_accessibility_setup_action, permission_pane_name, show_accessibility_setup,
};
use paneru_engine::client::{self, ClientCommand};
use paneru_engine::commands;
use paneru_engine::config;
use paneru_engine::ecs::setup_bevy_app;
use paneru_engine::ecs::state::StateQueryKind;
use paneru_engine::errors::{self, Result};
use paneru_engine::events::{self, Event, EventSender};
use paneru_engine::manager::{PERMISSION_REVOKED_EXIT_CODE, check_ax_privilege, screen_is_locked};
use paneru_engine::menubar::MenuBarManager;
use paneru_engine::miri_ax_probe;
use paneru_engine::parent_watch;
use paneru_engine::platform::{self, PlatformCallbacks, service};
use paneru_engine::reader::CommandReader;
use paneru_engine::wait_for_unlock;

use types::script_state::ScriptStateWrite;
use types::script_value::ScriptValue;
use types::wire::ScriptStateRequest;

// Miri development builds carry a separate identity, so macOS keeps their
// Accessibility grant apart from an installed release.
#[cfg(not(feature = "miri-developer"))]
embed_plist::embed_info_plist!("../assets/Info.plist");
#[cfg(feature = "miri-developer")]
embed_plist::embed_info_plist!("../assets/Info.developer.plist");

#[cfg(feature = "lua")]
pub const VERSION_STRING: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("PANERU_LUA_VERSION"),
    ")"
);
#[cfg(not(feature = "lua"))]
pub const VERSION_STRING: &str = concat!(env!("CARGO_PKG_VERSION"));

/// `Paneru` is the main command-line interface structure for the window manager.
/// It defines the available subcommands for controlling the Paneru daemon.
#[derive(Clone, Debug, Default, Parser)]
#[command(
    version = VERSION_STRING,
    author = clap::crate_authors!(),
    about = clap::crate_description!(),
)]
pub struct Paneru {
    /// The subcommand to execute (e.g., `launch`, `install`, `send-cmd`).
    #[clap(subcommand)]
    subcmd: Option<SubCmd>,
}

/// `SubCmd` enumerates the available command-line subcommands for `paneru`.
/// These subcommands allow users to launch the daemon, install/uninstall it as a service,
/// install/uninstall its app launcher, start/stop/restart the service, or send commands to
/// a running daemon.
#[derive(Clone, Debug, Default, Subcommand)]
pub enum SubCmd {
    /// Launches the `paneru` daemon directly in the console (default behavior).
    #[default]
    Launch,

    /// Installs the `paneru` daemon as a background service.
    Install,

    /// Uninstalls the `paneru` background service.
    Uninstall,

    /// Reinstalls the `paneru` background service.
    Reinstall,

    /// Installs a Paneru app launcher to `~/Applications`.
    InstallApp,

    /// Uninstalls the Paneru app launcher from `~/Applications`.
    UninstallApp,

    /// Starts the `paneru` background service.
    Start,

    /// Stops the `paneru` background service.
    Stop,

    /// Restarts the `paneru` background service.
    Restart,

    /// Shows the Paneru menu bar item and remembers the choice.
    #[command(name = "showmenu")]
    ShowMenu,

    /// Sends a command via a Unix socket to the running `paneru` daemon.
    SendCmd {
        #[arg(trailing_var_arg = true)]
        cmd: Vec<String>,
    },

    /// Queries structured state from the running daemon.
    Query {
        #[clap(subcommand)]
        query: QueryCmd,
    },

    /// Subscribes to structured state events from the running daemon.
    Subscribe {
        #[arg(long)]
        json: bool,
    },

    /// Reads and writes the script state store, the same one `paneru.state`
    /// gives a Lua script.
    State {
        #[clap(subcommand)]
        state: StateCmd,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum StateCmd {
    /// Prints the value stored under a key, or `null`.
    Get { key: String },
    /// Stores a value, given as JSON.
    Set { key: String, value: String },
    /// Removes a key.
    Remove { key: String },
    /// Stores a value only if the key still holds what it was read as. Both
    /// values are JSON, or `-` for "no value": absent in `expected`, a removal
    /// in `value`.
    Cas {
        key: String,
        expected: String,
        value: String,
    },
}

#[derive(Clone, Debug, Subcommand)]
pub enum QueryCmd {
    /// Prints the complete state document.
    State {
        #[arg(long)]
        json: bool,
    },
    /// Prints the virtual workspace list.
    VirtualWorkspaces {
        #[arg(long)]
        json: bool,
    },
    /// Prints the active focus/workspace state.
    Active {
        #[arg(long)]
        json: bool,
    },
    /// Prints the windows currently visible on screen, slivers excluded.
    OnScreen {
        #[arg(long)]
        json: bool,
    },
}

fn exit_code_from_app_exit(exit: bevy::app::AppExit) -> std::process::ExitCode {
    match exit {
        bevy::app::AppExit::Success => std::process::ExitCode::SUCCESS,
        bevy::app::AppExit::Error(code) => std::process::ExitCode::from(code.get()),
    }
}

fn handle_launch_setup_error<F>(
    err: &errors::Error,
    stop_service: F,
) -> Result<std::process::ExitCode>
where
    F: FnOnce() -> Result<()>,
{
    if matches!(err, errors::Error::PermissionDenied(_)) {
        warn!(
            "Accessibility permission was denied while launching Paneru: {err}. \
             Exiting with status {PERMISSION_REVOKED_EXIT_CODE} so the service supervisor can restart into permission wait."
        );
        Ok(std::process::ExitCode::from(PERMISSION_REVOKED_EXIT_CODE))
    } else {
        error!(
            "Error launching Paneru: {err}.\nStopping the service for now. You can restart it again with 'paneru restart'."
        );
        stop_service()?;
        Ok(std::process::ExitCode::SUCCESS)
    }
}

/// The main entry point of the `paneru` application.
/// It sets up logging and dispatches commands accordingly.
fn main() -> std::process::ExitCode {
    if paneru_engine::TEST_SUPPORT {
        eprintln!(
            "error: paneru binary was compiled with the test-support feature (e.g. via cargo test); rebuild with `cargo build --bin paneru`"
        );
        return std::process::ExitCode::FAILURE;
    }
    match run_main() {
        Ok(code) => code,
        Err(err) => {
            eprintln!("Error: {err:?}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn is_client_subcmd(subcmd: &SubCmd) -> bool {
    matches!(
        subcmd,
        SubCmd::ShowMenu
            | SubCmd::SendCmd { .. }
            | SubCmd::Query { .. }
            | SubCmd::Subscribe { .. }
            | SubCmd::State { .. }
    )
}

#[derive(Parser)]
#[command(name = "miri-ax-probe")]
struct AxProbe {
    #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
    target_pid: i32,
}

fn run_main() -> Result<std::process::ExitCode> {
    if std::env::args().nth(1).as_deref() == Some("miri-ax-probe") {
        let probe = AxProbe::parse_from(std::env::args().skip(1));
        miri_ax_probe::run(probe.target_pid)?;
        return Ok(std::process::ExitCode::SUCCESS);
    }

    let subcmd = Paneru::parse().subcmd.unwrap_or_default();

    // Pure client subcommands emit JSON or send one Mach message and exit;
    // skip tracing subscriber initialization unless RUST_LOG is requested.
    if !is_client_subcmd(&subcmd) || std::env::var_os("RUST_LOG").is_some() {
        tracing_subscriber::registry()
            .with(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
            .with(
                fmt::layer()
                    .with_level(true)
                    .with_line_number(true)
                    .with_file(true)
                    .with_target(true)
                    .with_thread_ids(false)
                    .with_writer(std::io::stderr)
                    .compact(),
            )
            .init();
    }

    let service = || service::Service::try_new(service::ID);

    maybe_warn_deprecated_options_for_service(&subcmd);

    match subcmd {
        SubCmd::Launch => {
            let (sender, receiver) = EventSender::new();
            let sender_c = sender.clone();
            // bevy's `TerminalCtrlCHandlerPlugin` was not fast enough. maybe because of its use of `Relaxed` atomic variable?
            ctrlc::set_handler(move || {
                let _ = sender_c.send(events::Event::Exit); // just drop the err. we are exiting anyway.
            })
            .map_err(|err| errors::Error::Generic(format!("setting Ctrl-C handler: {err}")))?;
            parent_watch::yield_on_request(sender.clone());
            parent_watch::exit_with_parent(sender.clone());
            CommandReader::new(sender.clone()).start()?;
            if !check_ax_privilege()
                && let Some(code) = exit_without_permission(parent_watch::started_by_app(), || {
                    wait_for_accessibility(sender.clone(), &receiver)
                })
            {
                return Ok(code);
            }
            if !wait_for_unlock(&receiver, screen_is_locked, Duration::from_millis(500)) {
                return Ok(std::process::ExitCode::SUCCESS);
            }
            match objc2::rc::autoreleasepool(|_| setup_bevy_app(sender, receiver)) {
                Ok(mut app) => {
                    let exit = app.run();
                    drop(app);
                    return Ok(exit_code_from_app_exit(exit));
                }
                Err(err) => {
                    return handle_launch_setup_error(&err, || {
                        service()?.stop()?;
                        Ok(())
                    });
                }
            }
        }
        SubCmd::Install => service()?.install()?,
        SubCmd::Uninstall => service()?.uninstall()?,
        SubCmd::Reinstall => service()?.reinstall()?,
        SubCmd::InstallApp => platform::app_launcher::AppLauncher::try_new()?.install()?,
        SubCmd::UninstallApp => platform::app_launcher::AppLauncher::try_new()?.uninstall()?,
        SubCmd::Start => service()?.start()?,
        SubCmd::Stop => service()?.stop()?,
        SubCmd::Restart => service()?.restart()?,
        SubCmd::ShowMenu => client::run(ClientCommand::Send(vec!["showmenu".to_string()]))?,
        SubCmd::SendCmd { cmd } => client::run(ClientCommand::Send(cmd))?,
        SubCmd::Query { query } => client::run(ClientCommand::Query(query.kind()))?,
        SubCmd::Subscribe { json: _ } => client::run(ClientCommand::Subscribe)?,
        SubCmd::State { state } => client::run(ClientCommand::ScriptState(state.request()?))?,
    }
    Ok(std::process::ExitCode::SUCCESS)
}

/// Decides what a launch without Accessibility permission does: `Some` ends it
/// with that code, and `None` goes on because the permission arrived.
///
/// An app that started the daemon asks for the permission itself. Paneru's own
/// dialog would name the wrong app there, and the app would take the waiting
/// daemon for a running one.
fn exit_without_permission(
    started_by_app: bool,
    wait: impl FnOnce() -> bool,
) -> Option<std::process::ExitCode> {
    if started_by_app {
        warn!(
            "{} permission is missing. Exiting with status {PERMISSION_REVOKED_EXIT_CODE} so the app that started Paneru can ask for it.",
            permission_pane_name()
        );
        return Some(std::process::ExitCode::from(PERMISSION_REVOKED_EXIT_CODE));
    }
    (!wait()).then_some(std::process::ExitCode::SUCCESS)
}

fn wait_for_accessibility(sender: EventSender, receiver: &Receiver<Event>) -> bool {
    let mut platform_callbacks = PlatformCallbacks::new(sender.clone());
    let _menu_bar =
        MenuBarManager::new_accessibility_required(platform_callbacks.main_thread_marker, sender);

    let action = show_accessibility_setup(platform_callbacks.main_thread_marker);
    handle_accessibility_setup_action(action);

    let pane = permission_pane_name();
    warn!(
        "{pane} permission is required. Paneru will remain in the menu bar and start automatically once access is granted."
    );

    loop {
        platform_callbacks.pump_cocoa_event_loop(1.0);

        if check_ax_privilege() {
            return true;
        }

        match receiver.try_recv() {
            Ok(
                Event::Exit
                | Event::Yield
                | Event::Command {
                    command: commands::Command::Quit,
                },
            )
            | Err(TryRecvError::Disconnected) => return false,
            Ok(event) => warn!(?event, pane, "ignoring event while waiting for permission"),
            Err(TryRecvError::Empty) => {}
        }
    }
}

impl QueryCmd {
    fn kind(&self) -> StateQueryKind {
        match self {
            QueryCmd::State { json: _ } => StateQueryKind::State,
            QueryCmd::VirtualWorkspaces { json: _ } => StateQueryKind::VirtualWorkspaces,
            QueryCmd::Active { json: _ } => StateQueryKind::Active,
            QueryCmd::OnScreen { json: _ } => StateQueryKind::OnScreen,
        }
    }
}

impl StateCmd {
    /// The request this asks the daemon for. Values arrive from the shell as
    /// JSON text and are parsed here, so nothing past this point deals in
    /// strings.
    fn request(&self) -> errors::Result<ScriptStateRequest> {
        /// The `-` that a shell caller writes for "there is no value here":
        /// absent in `expected`, a removal in `value`. It cannot collide with
        /// JSON, where a string is quoted.
        const ABSENT: &str = "-";

        let parse = |raw: &str| -> errors::Result<ScriptValue> {
            serde_json::from_str::<serde_json::Value>(raw)
                .map(ScriptValue::from)
                .map_err(|err| errors::Error::InvalidInput(format!("{raw:?} is not JSON: {err}")))
        };
        let maybe = |raw: &str| -> errors::Result<Option<ScriptValue>> {
            if raw == ABSENT {
                Ok(None)
            } else {
                parse(raw).map(Some)
            }
        };

        Ok(match self {
            StateCmd::Get { key } => ScriptStateRequest::Get { key: key.clone() },
            StateCmd::Set { key, value } => {
                ScriptStateRequest::Write(ScriptStateWrite::set(key.clone(), parse(value)?))
            }
            StateCmd::Remove { key } => {
                ScriptStateRequest::Write(ScriptStateWrite::remove(key.clone()))
            }
            StateCmd::Cas {
                key,
                expected,
                value,
            } => ScriptStateRequest::Write(ScriptStateWrite::compare_and_set(
                key.clone(),
                maybe(expected)?,
                maybe(value)?,
            )),
        })
    }
}

fn should_check_deprecated_options(subcmd: &SubCmd) -> bool {
    matches!(
        subcmd,
        SubCmd::Install | SubCmd::Uninstall | SubCmd::Start | SubCmd::Stop | SubCmd::Restart
    )
}

fn maybe_warn_deprecated_options_for_service(subcmd: &SubCmd) {
    if !should_check_deprecated_options(subcmd) {
        return;
    }

    // An init.lua disables the TOML entirely, so its contents — deprecated keys
    // included — are never read. Warning about them would be noise.
    #[cfg(feature = "lua")]
    if config::discover_lua_file().is_some() {
        return;
    }

    let Some(path) = config::discover_configuration_file() else {
        return;
    };

    match config::deprecated_options_in_file(&path) {
        Ok(keys) if !keys.is_empty() => {
            warn!(
                "detected deprecated [options] keys in `{}` while running a service command: {}. \
                 Please migrate to `[padding]`, `[swipe]`, and `[decorations.*]`.",
                path.display(),
                keys.join(", ")
            );
        }
        Ok(_) => {}
        Err(err) => {
            warn!(
                "could not inspect `{}` for deprecated options: {err}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
mod exit_code_tests {
    use super::{
        PERMISSION_REVOKED_EXIT_CODE, Paneru, SubCmd, exit_code_from_app_exit,
        exit_without_permission, handle_launch_setup_error,
    };
    use bevy::app::AppExit;
    use clap::Parser;
    use objc2_foundation::NSBundle;
    use paneru_engine::errors::Error;
    use paneru_engine::manager::accessibility_reset_command;
    use std::process::ExitCode;

    #[test]
    fn maps_success_and_permission_revoked_exit_codes() {
        assert_eq!(exit_code_from_app_exit(AppExit::Success), ExitCode::SUCCESS);
        assert_eq!(
            exit_code_from_app_exit(AppExit::from_code(PERMISSION_REVOKED_EXIT_CODE)),
            ExitCode::from(PERMISSION_REVOKED_EXIT_CODE)
        );
        assert_eq!(
            exit_code_from_app_exit(AppExit::from_code(
                paneru_engine::manager::WINDOW_CONFLICT_EXIT_CODE
            )),
            ExitCode::from(paneru_engine::manager::WINDOW_CONFLICT_EXIT_CODE)
        );
        assert_ne!(
            exit_code_from_app_exit(AppExit::from_code(PERMISSION_REVOKED_EXIT_CODE)),
            ExitCode::SUCCESS
        );
    }

    #[test]
    fn launch_without_permission_exits_77_under_an_app_and_waits_on_its_own() {
        let mut waited = false;
        let code = exit_without_permission(true, || {
            waited = true;
            true
        });
        assert_eq!(code, Some(ExitCode::from(PERMISSION_REVOKED_EXIT_CODE)));
        assert!(!waited, "the app that started Paneru shows its own setup");

        assert_eq!(exit_without_permission(false, || true), None);
        assert_eq!(
            exit_without_permission(false, || false),
            Some(ExitCode::SUCCESS)
        );
    }

    #[test]
    fn permission_denied_setup_error_exits_77_without_stopping_service() {
        let mut stop_called = false;
        let code = handle_launch_setup_error(
            &Error::PermissionDenied("accessibility revoked during unlock wait".into()),
            || {
                stop_called = true;
                Ok(())
            },
        )
        .expect("permission denied should return EX_NOPERM instead of erroring");
        assert_eq!(code, ExitCode::from(PERMISSION_REVOKED_EXIT_CODE));
        assert!(!stop_called);
    }

    #[test]
    fn non_permission_setup_error_stops_service_and_propagates_stop_errors() {
        let mut stop_called = false;
        let code = handle_launch_setup_error(&Error::Generic("config error".into()), || {
            stop_called = true;
            Ok(())
        })
        .expect("non-permission setup error should succeed after stopping service");
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(stop_called);

        let err = handle_launch_setup_error(&Error::Generic("config error".into()), || {
            Err(Error::Generic("launchctl stop failed".into()))
        })
        .expect_err("service stop failure should propagate");
        assert!(matches!(err, Error::Generic(msg) if msg.contains("launchctl stop failed")));
    }

    #[test]
    fn showmenu_is_a_direct_subcommand() {
        let cli = Paneru::try_parse_from(["paneru", "showmenu"]).unwrap();
        assert!(matches!(cli.subcmd, Some(SubCmd::ShowMenu)));
        assert!(Paneru::try_parse_from(["paneru", "showmenu", "extra"]).is_err());
    }

    #[test]
    fn accessibility_reset_targets_embedded_bundle_identity() {
        let bundle_id = NSBundle::mainBundle()
            .bundleIdentifier()
            .expect("the engine test binary embeds its bundle identity")
            .to_string();
        #[cfg(not(feature = "miri-developer"))]
        let embedded_plist = include_str!("../assets/Info.plist");
        #[cfg(feature = "miri-developer")]
        let embedded_plist = include_str!("../assets/Info.developer.plist");
        assert!(embedded_plist.contains(&format!("<string>{bundle_id}</string>")));

        #[cfg(not(feature = "miri-developer"))]
        assert_eq!(bundle_id, "io.github.samanyudas.miri.engine");
        #[cfg(feature = "miri-developer")]
        assert_eq!(bundle_id, "io.github.samanyudas.miri.dev.engine");

        let command = accessibility_reset_command(Some(&bundle_id))
            .expect("the runtime bundle identity permits a scoped reset");
        assert_eq!(command.get_program(), "/usr/bin/tccutil");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["reset", "Accessibility", bundle_id.as_str()]
        );
    }
}
