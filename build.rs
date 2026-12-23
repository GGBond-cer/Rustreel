fn main() {
    println!("cargo:rerun-if-changed=icons/rustreel.ico");
    // 签名盐值不随仓库分发：构建时通过环境变量注入，缺省为空串占位（签名将不匹配）。
    for (env_key, out_key) in [
        ("RUSTREEL_WEBSIGN_SALT", "RUSTREEL_WEBSIGN_SALT_EFFECTIVE"),
        ("RUSTREEL_FEED_SALT", "RUSTREEL_FEED_SALT_EFFECTIVE"),
    ] {
        println!("cargo:rerun-if-env-changed={env_key}");
        let v = std::env::var(env_key).unwrap_or_default();
        println!("cargo:rustc-env={out_key}={v}");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("icons/rustreel.ico");
        res.compile().expect("failed to embed icons/rustreel.ico");
    }
}