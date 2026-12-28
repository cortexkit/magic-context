use std::path::Path;

fn main() {
    let manifest = std::env::var_os("CARGO_MANIFEST_DIR").expect("Cargo gives the manifest path");
    let module = Path::new(&manifest)
        .parent()
        .expect("the crate is under crates/")
        .join("mc-module");
    println!(
        "cargo:rustc-env=MC_MODULE_MANIFEST_DIR={}",
        module.display()
    );
    println!("cargo:rerun-if-changed=build.rs");
}
