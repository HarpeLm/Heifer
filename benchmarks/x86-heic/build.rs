use std::{env, process::Command};

fn main() {
    let out = env::var("OUT_DIR").unwrap();
    let run = |program: &str, args: &[&str]| {
        assert!(Command::new(program).args(args).status().unwrap().success());
    };
    let include = env::var("BENCH_INCLUDE").unwrap_or("/usr/include".into());
    let object = format!("{out}/shim.o");
    run(
        "cc",
        &[
            "-O2",
            &format!("-I{include}"),
            "-c",
            "shim.c",
            "-o",
            &object,
        ],
    );
    run("ar", &["crs", &format!("{out}/libshim.a"), &object]);
    if let Ok(lib) = env::var("BENCH_LIB") {
        println!("cargo:rustc-link-search={lib}");
    }
    println!("cargo:rustc-link-search={out}");
    for lib in ["static=shim", "heif", "avcodec", "avutil"] {
        println!("cargo:rustc-link-lib={lib}");
    }
    println!("cargo:rerun-if-changed=shim.c");
}
