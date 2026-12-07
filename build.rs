// Puts the app icon into tinycord.exe (Windows builds only) and records the
// commit it was built from.
fn main() {
    // Which commit this exe is (the updater compares it with the newest release).
    println!("cargo:rerun-if-env-changed=GITHUB_SHA");
    let sha = std::env::var("GITHUB_SHA").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "dev".into());
    println!("cargo:rustc-env=TINYCORD_SHA={sha}");
    println!("cargo:rerun-if-changed=tinycord.rc");
    println!("cargo:rerun-if-changed=assets/tinycord.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("tinycord.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embedding the app icon");
    }
}
