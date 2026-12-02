// On 32-bit Windows MSVC, `extern "system"` (stdcall) functions are exported as
// `_Name@N`. OMSI looks them up by plain name via GetProcAddress, so we pass a
// .def file that exports the undecorated names.
fn main() {
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if arch == "x86" && os == "windows" && env == "msvc" {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        println!("cargo:rustc-cdylib-link-arg=/DEF:{dir}/exports.def");
        println!("cargo:rerun-if-changed=exports.def");
    }
}
