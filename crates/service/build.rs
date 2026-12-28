use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn git_output(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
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
        if Path::new(&head_path).exists() {
            println!("cargo:rerun-if-changed={head_path}");
            if let Ok(head) = fs::read_to_string(&head_path) {
                if let Some(reference) = head.trim().strip_prefix("ref: ") {
                    if let Some(ref_path) = git_output(&["rev-parse", "--git-path", reference]) {
                        if Path::new(&ref_path).exists() {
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

fn target_sdk_arch() -> &'static str {
    match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    }
}

fn parse_sdk_version(name: &str) -> Option<Vec<u32>> {
    let mut parts = Vec::new();
    for segment in name.split('.') {
        parts.push(segment.parse::<u32>().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

fn find_rc_exe() -> Option<PathBuf> {
    let arch = target_sdk_arch();

    // 1. Explicit WindowsSdkDir + WindowsSDKVersion from Visual Studio / CI environment.
    if let (Ok(sdk_dir), Ok(sdk_ver)) = (env::var("WindowsSdkDir"), env::var("WindowsSDKVersion")) {
        let ver = sdk_ver.trim_end_matches(['\\', '/']);
        let candidate = Path::new(&sdk_dir)
            .join("bin")
            .join(ver)
            .join(arch)
            .join("rc.exe");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    // 2. PATH search.
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("rc.exe");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    // 3. Standard Windows 10/11 Kits directory, highest numeric SDK version first.
    let mut kit_roots = Vec::new();
    if let Ok(pf86) = env::var("ProgramFiles(x86)") {
        kit_roots.push(
            PathBuf::from(pf86)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }
    if let Ok(pf) = env::var("ProgramFiles") {
        kit_roots.push(
            PathBuf::from(pf)
                .join("Windows Kits")
                .join("10")
                .join("bin"),
        );
    }

    for bin_root in kit_roots {
        if let Ok(entries) = fs::read_dir(&bin_root) {
            let mut versioned: Vec<(Vec<u32>, PathBuf)> = Vec::new();
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(ver) = entry.file_name().to_str().and_then(parse_sdk_version) else {
                    continue;
                };
                let candidate = path.join(arch).join("rc.exe");
                if candidate.is_file() {
                    versioned.push((ver, candidate));
                }
            }
            versioned.sort_by(|a, b| b.0.cmp(&a.0));
            if let Some((_, best)) = versioned.into_iter().next() {
                return Some(best);
            }
        }
        let fallback = bin_root.join(arch).join("rc.exe");
        if fallback.is_file() {
            return Some(fallback);
        }
    }

    None
}

fn parse_version_tuple(version: &str) -> [u16; 4] {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let build = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    [major, minor, patch, build]
}

fn render_version_rc(version: &str) -> String {
    let [major, minor, patch, build] = parse_version_tuple(version);
    let safe_version: String = version
        .chars()
        .filter(|c| c.is_ascii() && !matches!(c, '"' | '\\' | '\r' | '\n' | '\0'))
        .collect();
    format!(
        "1 VERSIONINFO\r\n\
         FILEVERSION {major},{minor},{patch},{build}\r\n\
         PRODUCTVERSION {major},{minor},{patch},{build}\r\n\
         FILEOS 0x40004\r\n\
         FILETYPE 0x1\r\n\
         BEGIN\r\n\
          BLOCK \"StringFileInfo\"\r\n\
          BEGIN\r\n\
           BLOCK \"040904B0\"\r\n\
           BEGIN\r\n\
            VALUE \"CompanyName\", \"shrimpdev-win\\0\"\r\n\
            VALUE \"FileDescription\", \"TailnetDesk Remote Desktop Service\\0\"\r\n\
            VALUE \"FileVersion\", \"{safe_version}\\0\"\r\n\
            VALUE \"OriginalFilename\", \"tailnet-desk-svc.exe\\0\"\r\n\
            VALUE \"ProductName\", \"TailnetDesk\\0\"\r\n\
            VALUE \"ProductVersion\", \"{safe_version}\\0\"\r\n\
           END\r\n\
          END\r\n\
          BLOCK \"VarFileInfo\"\r\n\
          BEGIN\r\n\
           VALUE \"Translation\", 0x409, 1200\r\n\
          END\r\n\
         END\r\n"
    )
}

fn link_version_resource() {
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    let version = env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION must be set");
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR must be set"));
    let rc_path = out_dir.join("tailnet-desk-svc-version.rc");
    let res_path = out_dir.join("tailnet-desk-svc-version.res");
    let rc_contents = render_version_rc(&version);

    let needs_compile = fs::read_to_string(&rc_path).ok().as_deref() != Some(rc_contents.as_str())
        || !res_path.is_file();

    if needs_compile {
        fs::write(&rc_path, rc_contents.as_bytes())
            .expect("failed to write tailnet-desk-svc version resource script");
        let rc_exe = find_rc_exe()
            .expect("Windows SDK rc.exe not found; required to embed tailnet-desk-svc VERSIONINFO");
        let output = Command::new(&rc_exe)
            .arg("/nologo")
            .arg("/fo")
            .arg(&res_path)
            .arg(&rc_path)
            .output()
            .expect("failed to invoke Windows SDK rc.exe");
        if !output.status.success() || !res_path.is_file() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            panic!(
                "rc.exe failed to compile version resource (status {:?}): {stdout}{stderr}",
                output.status.code()
            );
        }
    }

    println!(
        "cargo:rustc-link-arg-bin=tailnet-desk-svc={}",
        res_path.display()
    );
}

fn main() {
    // A new Windows has no Visual C++ runtime, and nothing here installs it.
    static_vcruntime::metabuild();
    println!("cargo:rerun-if-changed=service.manifest");
    emit_git_rerun_hints();
    println!("cargo:rustc-env=TND_BUILD_SHA={}", build_sha());
    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/service.manifest");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/MANIFESTINPUT:{manifest}");
        println!("cargo:rustc-link-arg-bin=tailnet-desk-svc=/DEPENDENTLOADFLAG:0x800");
        link_version_resource();
    }
}
