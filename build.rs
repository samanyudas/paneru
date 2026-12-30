const fn lua_version() -> &'static str {
    if cfg!(feature = "lua54") {
        "Lua 5.4"
    } else if cfg!(feature = "lua53") {
        "Lua 5.3"
    } else if cfg!(feature = "lua55") {
        "Lua 5.5"
    } else if cfg!(feature = "lua52") {
        "Lua 5.2"
    } else if cfg!(feature = "luajit") {
        "LuaJIT"
    } else {
        "unknown"
    }
}

fn main() {
    if cfg!(feature = "lua") || cfg!(feature = "module") {
        println!("cargo:rustc-env=PANERU_LUA_VERSION={}", lua_version());
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-undefined");
        println!("cargo:rustc-cdylib-link-arg=dynamic_lookup");
    }
}
