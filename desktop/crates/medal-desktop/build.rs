//! Build script compiling the macOS AppKit titlebar bridge for `medal-desktop`.

use std::env;
use std::path::PathBuf;
use std::process::{Command, exit};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=macos/titlebar.m");
    println!("cargo:rerun-if-env-changed=MACOSX_DEPLOYMENT_TARGET");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }

    let Ok(out_dir_raw) = env::var("OUT_DIR") else {
        eprintln!("medal-desktop build.rs: OUT_DIR is not set");
        exit(1);
    };
    let out_dir = PathBuf::from(out_dir_raw);
    let obj_path = out_dir.join("medal_macos_titlebar.o");
    let lib_path = out_dir.join("libmedal_macos_titlebar.a");

    let mut clang = Command::new("clang");
    clang.args([
        "-c",
        "-fobjc-arc",
        "-ObjC",
        "-O2",
        "-Wall",
        "-Wextra",
        "-Werror",
    ]);

    match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => {
            clang.args(["-arch", "arm64"]);
        }
        Ok("x86_64") => {
            clang.args(["-arch", "x86_64"]);
        }
        _ => {}
    }

    if let Ok(target) = env::var("MACOSX_DEPLOYMENT_TARGET")
        && !target.trim().is_empty()
    {
        clang.arg(format!("-mmacosx-version-min={}", target.trim()));
    }

    clang.arg("-o").arg(&obj_path).arg("macos/titlebar.m");
    run_checked(&mut clang, "clang");

    let mut ar = Command::new("ar");
    ar.arg("rcs").arg(&lib_path).arg(&obj_path);
    run_checked(&mut ar, "ar");

    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static:+whole-archive=medal_macos_titlebar");
    println!("cargo:rustc-link-lib=framework=AppKit");
    println!("cargo:rustc-link-lib=framework=Foundation");
}

fn run_checked(cmd: &mut Command, tool: &str) {
    match cmd.status() {
        Ok(status) if status.success() => {}
        Ok(status) => {
            eprintln!("medal-desktop build.rs: `{tool}` exited with status {status}");
            exit(1);
        }
        Err(err) => {
            eprintln!("medal-desktop build.rs: failed to spawn `{tool}`: {err}");
            exit(1);
        }
    }
}
