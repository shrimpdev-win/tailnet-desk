use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const ICON: &str = "../../src-tauri/icons/icon.ico";

// Keep the frozen manifest unchanged. The build host hashes the exact copy
// included in the executable. Neither the path nor its contents are shell code.
fn digest(file: &Path) -> String {
    let shell = PathBuf::from(env::var_os("SystemRoot").expect("SystemRoot"))
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let output = Command::new(shell)
        .env("TND_BUILD_INPUT", file)
        .args(["-NoProfile", "-NonInteractive", "-Command",
            "$ErrorActionPreference='Stop'; (Get-FileHash -Algorithm SHA256 -LiteralPath $env:TND_BUILD_INPUT).Hash"])
        .output().expect("start SHA-256 calculation");
    let hash = String::from_utf8(output.stdout)
        .expect("ASCII digest")
        .trim()
        .to_ascii_lowercase();
    assert!(
        output.status.success() && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "failed to hash TND_NSIS_PAYLOAD"
    );
    hash
}

fn main() {
    // A new Windows has no Visual C++ runtime, and the setup must start there.
    static_vcruntime::metabuild();
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg=/DEPENDENTLOADFLAG:0x800");
    }
    println!("cargo:rerun-if-env-changed=TND_NSIS_PAYLOAD");
    println!("cargo:rerun-if-changed={ICON}");
    println!("cargo:rerun-if-changed=setup.manifest");
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let dest = out.join("payload.bin");
    let hash = if let Some(path) = env::var_os("TND_NSIS_PAYLOAD") {
        let source = PathBuf::from(path)
            .canonicalize()
            .expect("missing TND_NSIS_PAYLOAD");
        println!("cargo:rerun-if-changed={}", source.display());
        assert!(
            fs::copy(source, &dest).expect("copy NSIS payload") > 0,
            "empty NSIS payload"
        );
        digest(&dest)
    } else {
        fs::write(&dest, []).unwrap();
        String::new()
    };
    fs::write(
        out.join("payload.rs"),
        format!(
            "const HAS_PAYLOAD: bool = {};\nconst PAYLOAD_SHA256: &str = {hash:?};\n",
            !hash.is_empty()
        ),
    )
    .unwrap();
    let mut resource = tauri_winres::WindowsResource::new();
    resource
        .set_icon(ICON)
        .set("ProductName", "TailnetDesk")
        .set("FileDescription", "TailnetDesk 설치 마법사")
        .set("CompanyName", "shrimpdev-win")
        .set("LegalCopyright", "GPL-3.0-only")
        .set("OriginalFilename", "tailnet-desk-setup.exe")
        .set("ProductVersion", env!("CARGO_PKG_VERSION"))
        .set("FileVersion", env!("CARGO_PKG_VERSION"));
    resource
        .set_manifest_file("setup.manifest")
        .compile()
        .expect("embed TailnetDesk icon, version info and asInvoker manifest");
}
