// Puts the app icon into tinycord.exe (Windows builds only).
fn main() {
    println!("cargo:rerun-if-changed=tinycord.rc");
    println!("cargo:rerun-if-changed=assets/tinycord.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("tinycord.rc", embed_resource::NONE)
            .manifest_optional()
            .expect("embedding the app icon");
    }
}
