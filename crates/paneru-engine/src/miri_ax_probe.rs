use accessibility_sys::{AXIsProcessTrusted, kAXErrorSuccess, kAXRoleAttribute};
use clap::Parser;
use objc2_core_foundation::CFString;
use objc2_foundation::NSBundle;
use serde::Serialize;

use crate::errors::Result;
use crate::manager::ax_ffi;

#[derive(Parser)]
#[command(name = "miri-ax-probe")]
struct Probe {
    #[arg(long, value_parser = clap::value_parser!(i32).range(1..))]
    target_pid: i32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Observation {
    schema_version: u8,
    pid: u32,
    target_pid: i32,
    trusted: bool,
    messaging_timeout_code: i32,
    read_code: i32,
    role: Option<String>,
    executable: String,
    bundle_identifier: Option<String>,
}

pub fn run() -> Result<()> {
    let probe = Probe::parse_from(std::env::args().skip(1));
    let observation = objc2::rc::autoreleasepool(|_| -> Result<Observation> {
        let element = ax_ffi::create_application(probe.target_pid).map_err(|_| {
            crate::errors::Error::InvalidInput(format!(
                "AXUIElementCreateApplication returned null for pid {}",
                probe.target_pid
            ))
        })?;
        let name = CFString::from_static_str(kAXRoleAttribute);
        let messaging_timeout_code = match ax_ffi::set_messaging_timeout(&element, 1.0) {
            Ok(()) => kAXErrorSuccess,
            Err(code) => code,
        };
        let (read_code, role) = match ax_ffi::copy_attribute_value(&element, &name) {
            Ok(value) => (
                kAXErrorSuccess,
                value.and_then(|value| {
                    value
                        .downcast::<CFString>()
                        .ok()
                        .map(|value| value.to_string())
                }),
            ),
            Err(code) => (code, None),
        };
        Ok(Observation {
            schema_version: 1,
            pid: std::process::id(),
            target_pid: probe.target_pid,
            // SAFETY: `AXIsProcessTrusted` takes no arguments and is safe to call from any thread.
            trusted: unsafe { AXIsProcessTrusted() },
            messaging_timeout_code,
            read_code,
            role,
            executable: std::env::current_exe()?.to_string_lossy().into_owned(),
            bundle_identifier: NSBundle::mainBundle()
                .bundleIdentifier()
                .map(|identifier| identifier.to_string()),
        })
    })?;
    println!("{}", serde_json::to_string(&observation)?);
    Ok(())
}
