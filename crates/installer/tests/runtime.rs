//! A new Windows has no Visual C++ runtime. A program that needs it does not start there.

#[test]
fn starts_without_the_visual_cpp_runtime() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_tailnet-desk-setup")).unwrap();
    for dll in ["VCRUNTIME140", "MSVCP140"] {
        let needed = program
            .windows(dll.len())
            .any(|bytes| bytes.eq_ignore_ascii_case(dll.as_bytes()));
        assert!(!needed, "needs {dll}");
    }
}
