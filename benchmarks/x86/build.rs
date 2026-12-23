//! Compiles the C side that calls dav1d. `DAV1D_PREFIX` is where dav1d is installed.
use std::process::Command;

fn main() {
    let prefix = std::env::var("DAV1D_PREFIX").expect("DAV1D_PREFIX");
    let out = std::env::var("OUT_DIR").unwrap();
    let run = |c: &mut Command| assert!(c.status().unwrap().success());
    run(Command::new("cc")
        .args(["-O2", "-c", "shim.c", "-o"])
        .arg(format!("{out}/shim.o"))
        .arg(format!("-I{prefix}/include")));
    run(Command::new("ar")
        .arg("crs")
        .arg(format!("{out}/libshim.a"))
        .arg(format!("{out}/shim.o")));
    println!("cargo:rustc-link-search={out}");
    println!("cargo:rustc-link-lib=static=shim");
    println!("cargo:rustc-link-search={prefix}/lib");
    println!("cargo:rustc-link-lib=dav1d");
    println!("cargo:rerun-if-changed=shim.c");
    println!("cargo:rerun-if-env-changed=DAV1D_PREFIX");
}
