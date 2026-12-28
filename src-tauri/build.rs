fn main() {
    // tauri-build does not watch the icon that it embeds in the executable.
    println!("cargo:rerun-if-changed=icons");
    // Embedded assets track edits, but a newly added file has no previous dependency.
    println!("cargo:rerun-if-changed=../ui");
    tauri_build::build()
}
