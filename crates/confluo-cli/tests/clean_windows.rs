#![cfg(windows)]

#[test]
fn the_program_starts_without_the_visual_c_runtime() {
    let program = std::fs::read(env!("CARGO_BIN_EXE_confluo")).unwrap().to_ascii_lowercase();
    for library in ["vcruntime140", "msvcp140", "vcruntime140_1"] {
        let import = format!("{library}.dll\0");
        assert!(!program.windows(import.len()).any(|w| w == import.as_bytes()), "needs {library}.dll");
    }
}
