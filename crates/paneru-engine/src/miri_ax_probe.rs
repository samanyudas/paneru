use std::ptr::NonNull;

use accessibility_sys::{
    AXIsProcessTrusted, AXUIElementCopyAttributeValue, AXUIElementCreateApplication,
    AXUIElementSetMessagingTimeout, kAXRoleAttribute,
};
use clap::Parser;
use objc2_core_foundation::{CFRetained, CFString, CFType};
use objc2_foundation::NSBundle;
use serde::Serialize;

use crate::errors::Result;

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
        // SAFETY: `probe.target_pid` is a validated positive PID; the returned
        // `AXUIElementRef` is checked for null immediately below.
        let element = unsafe { AXUIElementCreateApplication(probe.target_pid) };
        let Some(element_ptr) = NonNull::new(element.cast()) else {
            return Err(crate::errors::Error::InvalidInput(format!(
                "AXUIElementCreateApplication returned null for pid {}",
                probe.target_pid
            )));
        };
        // SAFETY: `element_ptr` is non-null and owned per the CoreFoundation Create rule
        // from `AXUIElementCreateApplication`.
        let element: CFRetained<CFType> = unsafe { CFRetained::from_raw(element_ptr) };
        let name = CFString::from_static_str(kAXRoleAttribute);
        let mut value = std::ptr::null();
        // SAFETY: `element` is a live `AXUIElementRef` retained for the duration of the call.
        let messaging_timeout_code = unsafe {
            AXUIElementSetMessagingTimeout(CFRetained::as_ptr(&element).as_ptr().cast(), 1.0)
        };
        #[expect(
            clippy::disallowed_methods,
            reason = "one-shot standalone Accessibility probe CLI targeting a single fixture PID"
        )]
        // SAFETY: `element` is a live `AXUIElementRef`, `name` is a live `CFString`,
        // and `value` is a valid out-pointer.
        let read_code = unsafe {
            AXUIElementCopyAttributeValue(
                CFRetained::as_ptr(&element).as_ptr().cast(),
                (&raw const *name).cast(),
                &raw mut value,
            )
        };
        let role = NonNull::new(value.cast_mut()).and_then(|ptr| {
            // SAFETY: `AXUIElementCopyAttributeValue` transfers ownership (+1 retain)
            // when it writes a non-null `CFTypeRef` into `value`.
            let value: CFRetained<CFType> = unsafe { CFRetained::from_raw(ptr.cast()) };
            value
                .downcast::<CFString>()
                .ok()
                .map(|value| value.to_string())
        });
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
