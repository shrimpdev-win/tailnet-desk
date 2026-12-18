fn main() {
    println!("cargo:rerun-if-changed=service.manifest");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/service.manifest");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFESTINPUT:{manifest}");
    }
}
