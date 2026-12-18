fn git_output(args: &[&str]) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())?;
    let text = String::from_utf8(out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn emit_git_rerun_hints() {
    if let Some(head_path) = git_output(&["rev-parse", "--git-path", "HEAD"]) {
        if std::path::Path::new(&head_path).exists() {
            println!("cargo:rerun-if-changed={head_path}");
            if let Ok(head) = std::fs::read_to_string(&head_path) {
                if let Some(reference) = head.trim().strip_prefix("ref: ") {
                    if let Some(ref_path) = git_output(&["rev-parse", "--git-path", reference]) {
                        if std::path::Path::new(&ref_path).exists() {
                            println!("cargo:rerun-if-changed={ref_path}");
                        }
                    }
                }
            }
        }
    }
}

fn build_sha() -> String {
    git_output(&["rev-parse", "--short", "HEAD"])
        .filter(|sha| sha.len() <= 16 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".to_owned())
}

fn main() {
    println!("cargo:rerun-if-changed=service.manifest");
    emit_git_rerun_hints();
    println!("cargo:rustc-env=TND_BUILD_SHA={}", build_sha());
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/service.manifest");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFESTINPUT:{manifest}");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/DEPENDENTLOADFLAG:0x800");
    }
}
