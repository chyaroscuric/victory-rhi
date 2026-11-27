//! Exports the D3D12 Agility SDK symbols from the executable (see
//! `D3D12SDKVersion` in `main.rs`): an executable exports nothing unless
//! the linker is told to.

fn main() {
    println!("cargo:rerun-if-env-changed=VICTORY_D3D12_SDK_VERSION");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKVersion,DATA");
        println!("cargo:rustc-link-arg-bins=/EXPORT:D3D12SDKPath,DATA");
    }
}
