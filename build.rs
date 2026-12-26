use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

fn blood_bin() -> Option<PathBuf> {
    if let Ok(v) = env::var("BLOOD_BIN") {
        return Some(PathBuf::from(v));
    }
    if let Ok(home) = env::var("HOME") {
        let p = Path::new(&home).join(".blood/bin/blood");
        if p.exists() {
            return Some(p);
        }
        let p2 = Path::new(&home).join(".local/blood/blood");
        if p2.exists() {
            return Some(p2);
        }
    }
    None
}

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let blood_dir = manifest.join("blood");
    println!("cargo:rerun-if-changed=blood/hyperemia/src");
    println!("cargo:rerun-if-changed=blood/hyperemia/package.blood");
    println!("cargo:rerun-if-env-changed=BLOOD_BIN");
    println!("cargo:rerun-if-env-changed=BLOOD_LIB");

    if let Ok(lib) = env::var("BLOOD_LIB") {
        let lib_path = PathBuf::from(lib);
        let dir = lib_path.parent().unwrap().to_path_buf();
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=dylib=hyperemia_blood");
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let so = out_dir.join("libhyperemia_blood.so");
    let header = out_dir.join("hyperemia.h");

    match blood_bin() {
        Some(bin) => {
            let status = Command::new(&bin)
                .args(["build", "hyperemia", "--emit", "cdylib", "--emit-header"])
                .arg(&header)
                .arg("-o")
                .arg(&so)
                .current_dir(&blood_dir)
                .status()
                .expect("failed to run blood compiler");
            assert!(status.success(), "blood build failed (see output above)");
        }
        None => {
            let prebuilt = blood_dir.join("libhyperemia_blood.so");
            assert!(
                prebuilt.exists(),
                "no blood compiler found and no prebuilt libhyperemia_blood.so in blood/. \
                 Install Blood (https://github.com/anomalyco/blood) or set BLOOD_BIN / BLOOD_LIB."
            );
            std::fs::copy(&prebuilt, &so).expect("copy prebuilt blood lib");
        }
    }
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=dylib=hyperemia_blood");
}
