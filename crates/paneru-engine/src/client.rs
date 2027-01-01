//! The `paneru …` CLI side of the protocol: sends requests to the running
//! daemon and prints the answer as JSON. This is the only place JSON is
//! produced; the daemon and its clients otherwise speak typed `MessagePack`
//! values.

use crate::types::state::{StateEvent, StateQueryKind};
use crate::types::wire::{
    self, Error as WireError, QueryPayload, Request, Response, ScriptStateRequest,
    ScriptStateResponse, SendPort, Sender, service_name,
};
use futures_lite::StreamExt;

use crate::errors::{Error, Result};

/// Connects to the running daemon.
///
/// # Errors
///
/// Returns a plain "paneru is not running" error when no daemon is running.
fn connect() -> Result<Sender<Request>> {
    wire::connect(&service_name()).map_err(|err| match err {
        WireError::NotRunning => Error::Generic("paneru is not running".to_string()),
        other => Error::from(other),
    })
}

/// Sends a command without waiting for a reply.
///
/// # Errors
///
/// If the daemon cannot be reached.
pub async fn send_command(argv: impl IntoIterator<Item = String>) -> Result<()> {
    let argv = argv.into_iter().collect::<Vec<_>>();
    let borrowed = argv.iter().map(String::as_str).collect::<Vec<_>>();
    let command = crate::types::argv::parse_command(&borrowed)?;

    connect()?.send(&Request::Command(command)).await?;
    Ok(())
}

/// Asks for part of the state document and prints it as JSON.
///
/// # Errors
///
/// If the daemon cannot be reached or answers with a failure.
pub async fn query(kind: StateQueryKind) -> Result<String> {
    let response: Response = connect()?.call(&Request::Query(kind)).await?;

    match response {
        Response::Query(payload) => render(&payload),
        other => Err(unexpected(&other)),
    }
}

/// Reads or writes the script-state store and prints the answer as JSON.
///
/// # Errors
///
/// If the daemon cannot be reached or answers with a failure.
pub async fn script_state(request: ScriptStateRequest) -> Result<String> {
    let response: Response = connect()?.call(&Request::ScriptState(request)).await?;

    let answer = match response {
        Response::ScriptState(answer) => answer,
        other => return Err(unexpected(&other)),
    };

    let value = match answer {
        // Nested under `value` so a stored `null` is distinguishable from an
        // absent key.
        ScriptStateResponse::Value(value) => serde_json::json!({
            "value": value.map(serde_json::Value::from),
        }),
        ScriptStateResponse::Write(outcome) => outcome
            .to_json()
            .map_err(|err| Error::Generic(err.to_string()))?,
    };
    Ok(value.to_string())
}

/// Streams state events to stdout, one JSON object per line, until interrupted.
///
/// # Errors
///
/// If the daemon cannot be reached.
pub async fn subscribe() -> Result<()> {
    use std::io::Write;

    let events = connect()?
        .subscribe::<StateEvent>(&Request::Subscribe)
        .await?;
    let mut events = std::pin::pin!(events);

    while let Some(delivery) = events.next().await {
        let event = match delivery {
            Ok(delivery) => delivery.value,
            // The daemon exiting ends the subscription normally.
            Err(WireError::PeerGone) => break,
            Err(err) => return Err(Error::from(err)),
        };

        let line = event
            .to_json()
            .map_err(|err| Error::Generic(err.to_string()))?
            .to_string();
        let mut stdout = std::io::stdout();
        // Flush per line: callers pipe this into readers expecting immediate lines.
        if writeln!(stdout, "{line}")
            .and_then(|()| stdout.flush())
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

/// Runs one client subcommand to completion.
///
/// The single place the CLI blocks; everything above is `async`.
///
/// # Errors
///
/// Whatever the subcommand reports.
pub fn run(command: ClientCommand) -> Result<()> {
    futures_lite::future::block_on(async move {
        match command {
            ClientCommand::Send(argv) => send_command(argv).await,
            ClientCommand::Query(kind) => {
                println!("{}", query(kind).await?);
                Ok(())
            }
            ClientCommand::ScriptState(request) => {
                println!("{}", script_state(request).await?);
                Ok(())
            }
            ClientCommand::Subscribe => subscribe().await,
        }
    })
}

/// What a CLI invocation wants of the daemon, including how to print the
/// answer. Distinct from [`Request`], which is only what crosses to the daemon.
#[derive(Debug)]
pub enum ClientCommand {
    Send(Vec<String>),
    Query(StateQueryKind),
    ScriptState(ScriptStateRequest),
    Subscribe,
}

/// Renders a query answer as the JSON its kind has always produced, writing
/// directly via `serde_json::to_string` without building an intermediate
/// `serde_json::Value` tree.
fn render(payload: &QueryPayload) -> Result<String> {
    let rendered = match payload {
        QueryPayload::State(state) => serde_json::to_string(state),
        QueryPayload::VirtualWorkspaces(rows) => serde_json::to_string(rows),
        QueryPayload::Active(active) => serde_json::to_string(active),
        QueryPayload::OnScreen(windows) => serde_json::to_string(windows),
    };
    rendered.map_err(|err| Error::Generic(err.to_string()))
}

/// The daemon answered something this request never asks for.
fn unexpected(response: &Response) -> Error {
    match response {
        Response::Error(message) => Error::Generic(message.clone()),
        other => Error::Generic(format!("unexpected response: {other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::state::{
        ActiveState, Frame, QueryState, VirtualWorkspaceState, WindowPresence, WindowState,
    };

    #[test]
    fn render_matches_query_payload_to_json() {
        let active = ActiveState {
            display_id: Some(1),
            native_workspace_id: Some(10),
            virtual_workspace_number: Some(1),
            focused_window_id: Some(42),
            focused_bundle_id: Some("com.example.app".to_string()),
            focused_app_name: Some("Example".to_string()),
            focused_window_title: Some("Main".to_string()),
        };
        let window = WindowState {
            window_id: 42,
            bundle_id: "com.example.app".to_string(),
            app_name: "Example".to_string(),
            title: "Main".to_string(),
            role: Some("AXWindow".to_string()),
            subrole: Some("AXStandardWindow".to_string()),
            presence: WindowPresence {
                focused: true,
                visible: true,
            },
            floating: false,
            minimized: false,
            display_id: Some(1),
            frame: Some(Frame {
                x: 0,
                y: 25,
                width: 800,
                height: 600,
            }),
            column: Some(0),
            row: Some(0),
            tabbed: false,
            column_active: Some(true),
            auto_floats: None,
            manual_override: None,
            width_share: None,
        };
        let ws = VirtualWorkspaceState {
            number: 1,
            native_workspace_id: 10,
            display_id: Some(1),
            active: true,
            shown: true,
            windows: vec![window.clone()],
        };
        let state = QueryState {
            version: 1,
            timestamp: 123,
            overview_open: false,
            active: active.clone(),
            virtual_workspaces: vec![ws.clone()],
        };

        for payload in [
            QueryPayload::State(Box::new(state)),
            QueryPayload::VirtualWorkspaces(vec![ws]),
            QueryPayload::Active(Box::new(active)),
            QueryPayload::OnScreen(vec![window]),
        ] {
            let direct: serde_json::Value =
                serde_json::from_str(&render(&payload).expect("renders directly"))
                    .expect("valid JSON");
            let via_value = payload.to_json().expect("serializes to value");
            assert_eq!(direct, via_value);
        }
    }
}
