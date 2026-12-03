// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use std::{env, path::PathBuf};

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap());
    let linux_script = manifest.join("link.ld");
    let test_script = manifest.join("../runtime/link.ld");
    println!("cargo:rerun-if-changed={}", linux_script.display());
    println!("cargo:rerun-if-changed={}", test_script.display());
    if env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!(
            "cargo:rustc-link-arg-bin=linux=-T{}",
            linux_script.display()
        );
        println!("cargo:rustc-link-arg-tests=-T{}", test_script.display());
    }
}
