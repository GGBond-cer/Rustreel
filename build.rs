fn main() {
    println!("cargo:rerun-if-changed=icons/rustreel.ico");
    for (env_key, out_key, default_value) in [
        ("RUSTREEL_WEBSIGN_SALT", "RUSTREEL_WEBSIGN_SALT_EFFECTIVE", "
A96D855A08C0A9707F8BEF0D9A527E4E
"),
        ("RUSTREEL_FEED_SALT", "RUSTREEL_FEED_SALT_EFFECTIVE", "
dhzx
"),
    ] {
        println!("cargo:rerun-if-env-changed={env_key}");
        let v = std::env::var(env_key).ok().filter(|s| !s.is_empty()).unwrap_or_else(|| default_value.to_string());
        println!("cargo:rustc-env={out_key}={v}");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/rustreel.ico");
        res.compile().expect("failed to embed icons/rustreel.ico");
    }
}
