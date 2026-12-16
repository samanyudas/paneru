use cfg_if::cfg_if;

macro_rules! lua_version_cfg_if {
    ( $( $feat:literal => $ver:literal ),+ $(,)? ) => {
        cfg_if! {
            $(
                if #[cfg(feature = $feat)] {
                    pub(crate) const LUA_VERSION: &'static str = $ver;
                } else
            )+
            {
                pub(crate) const LUA_VERSION: &'static str = "unknown";
            }
        }
    };
}

lua_version_cfg_if!(
    "lua54" => "Lua 5.4",
    "lua53" => "Lua 5.3",
    "lua55" => "Lua 5.5",
    "lua52" => "Lua 5.2",
    "luajit" => "LuaJIT",
);

fn main() {
    if cfg!(feature = "lua") || cfg!(feature = "module") {
        println!("cargo:rustc-env=PANERU_LUA_VERSION={LUA_VERSION}");
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo:rustc-cdylib-link-arg=-undefined");
        println!("cargo:rustc-cdylib-link-arg=dynamic_lookup");
    }
}
