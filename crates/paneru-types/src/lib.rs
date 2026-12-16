//! Shared wire types, command definitions, and Lua API helpers for `paneru`.

#![allow(
    clippy::needless_pass_by_value,
    reason = "mlua callback signatures are by-value by contract"
)]

pub mod types;

#[cfg(feature = "lua-base")]
pub mod lua {
    pub mod client;
    pub mod shared;
}
