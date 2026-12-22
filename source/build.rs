fn main() {
    // Builds with debug assertions (where main.rs compiles the e2e tests) carry element debug
    // info, which their ElementHandle lookups need. Only ever switch it on, so
    // SLINT_EMIT_DEBUG_INFO still works for other builds.
    let mut config = slint_build::CompilerConfiguration::new();
    if std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS").is_some() {
        config = config.with_debug_info(true);
    }
    slint_build::compile_with_config(".", config).expect("Slint build failed");
}
