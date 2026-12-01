// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use std::{env, ffi::OsString, path::Path};

use crate::{
    BuildOptions, Initramfs, Target, build_std, cargo_command, execute, package_init,
    target_directory, usage, workspace_root,
};

const CLIPPY_FLAGS: &[&str] = &[
    "--",
    "-D",
    "warnings",
    "--force-warn",
    "clippy::too_many_lines",
];
const BAREMETAL_LIB_FEATURES: &str = "arona-arch/baremetal,arona-arch/embedded-initramfs,arona-runtime/program,arona-init/baremetal,arona-devmgr/baremetal,arona-logger/baremetal,arona-fs/baremetal,arona-linux/baremetal,arona-lwip/baremetal,arona-net/baremetal";
const BAREMETAL_USER_TEST_FEATURES: &str = "arona-runtime/program,arona-devmgr/baremetal,arona-logger/baremetal,arona-fs/baremetal,arona-linux/baremetal,arona-lwip/baremetal,arona-net/baremetal";

pub(super) fn run(mut arguments: impl Iterator<Item = OsString>) -> Result<(), String> {
    let Some(mode) = arguments.next() else {
        return Err(usage());
    };
    let mode = mode
        .into_string()
        .map_err(|_| "check arguments must be valid UTF-8".to_owned())?;
    match mode.as_str() {
        "--host" => {
            if arguments.next().is_some() {
                return Err(usage());
            }
            check_host()
        }
        "--baremetal" => {
            let Some(target) = arguments.next() else {
                return Err(usage());
            };
            if arguments.next().is_some() {
                return Err(usage());
            }
            let target = target
                .into_string()
                .map_err(|_| "target must be valid UTF-8".to_owned())?;
            check_baremetal(Target::parse(&target)?)
        }
        _ => Err(usage()),
    }
}

fn check_host() -> Result<(), String> {
    let root = workspace_root()?;

    let mut fmt = cargo_command(root.clone());
    fmt.args(["fmt", "--all", "--", "--check"]);
    execute(fmt)?;

    let mut clippy = cargo_command(root.clone());
    clippy
        .args([
            "clippy",
            "--locked",
            "--workspace",
            "--all-targets",
            "--features",
            "arona-devmgr/host-tests,arona-fs/host-tests",
        ])
        .args(CLIPPY_FLAGS);
    execute(clippy)?;

    let mut test = cargo_command(root.clone());
    test.args([
        "test",
        "--locked",
        "--workspace",
        "--features",
        "arona-devmgr/host-tests,arona-fs/host-tests",
    ]);
    execute(test)?;

    check_doc(&root, &["--workspace"])?;
    check_doc(
        &root,
        &["-p", "arona-kernel", "--target", Target::Riscv64.triple()],
    )?;
    check_doc(
        &root,
        &[
            "-p",
            "arona-kernel",
            "--target",
            Target::LoongArch64.triple(),
        ],
    )?;

    Ok(())
}

fn check_doc(root: &Path, args: &[&str]) -> Result<(), String> {
    let mut command = cargo_command(root.to_path_buf());
    command
        .env("RUSTDOCFLAGS", "-D warnings")
        .args(["doc", "--locked", "--no-deps"])
        .args(args);
    execute(command)
}

fn check_baremetal(target: Target) -> Result<(), String> {
    let root = workspace_root()?;
    let triple = target.triple();
    let archive = match env::var_os("ARONA_INITRAMFS") {
        Some(path) => path.into(),
        None => {
            let path = target_directory(&root)
                .join(triple)
                .join("debug")
                .join("initramfs.cpio");
            if path.exists() {
                path
            } else {
                package_init(
                    &BuildOptions {
                        target,
                        release: false,
                        initramfs: Initramfs::Embedded,
                        rootfs: None,
                        net: false,
                    },
                    None,
                )?
            }
        }
    };

    let mut libs = cargo_command(root.clone());
    build_std(&mut libs);
    libs.env("ARONA_INITRAMFS", &archive)
        .args([
            "clippy",
            "--locked",
            "--workspace",
            "--exclude",
            "xtask",
            "--lib",
            "--bins",
            "--target",
            triple,
            "--features",
            BAREMETAL_LIB_FEATURES,
        ])
        .args(CLIPPY_FLAGS);
    execute(libs)?;

    let mut arch_tests = cargo_command(root.clone());
    build_std(&mut arch_tests);
    arch_tests
        .args([
            "clippy",
            "--locked",
            "-p",
            "arona-arch",
            "--features",
            "baremetal",
            "--test",
            "paging",
            "--test",
            "allocator",
            "--test",
            "trap",
            "--test",
            "execution",
            "--test",
            "timer",
            "--test",
            "interrupt",
            "--test",
            "kperf",
            "--test",
            "perf",
            "--target",
            triple,
        ])
        .args(CLIPPY_FLAGS);
    execute(arch_tests)?;

    let mut user_tests = cargo_command(root);
    build_std(&mut user_tests);
    user_tests
        .args([
            "clippy",
            "--locked",
            "--tests",
            "-p",
            "arona-runtime",
            "-p",
            "arona-devmgr",
            "-p",
            "arona-logger",
            "-p",
            "arona-fs",
            "-p",
            "arona-linux",
            "-p",
            "arona-lwip",
            "-p",
            "arona-net",
            "--features",
            BAREMETAL_USER_TEST_FEATURES,
            "--target",
            triple,
        ])
        .args(CLIPPY_FLAGS);
    execute(user_tests)?;

    Ok(())
}
