// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Build user performance images for the shared case discovery protocol.

use super::{Options, artifacts, command_output, linux_test};
use crate::{BuildOptions, Initramfs, Target, append_entry, build_std, cargo_command, test};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

pub(super) fn build(
    options: &mut Options,
    root: &Path,
    directory: &Path,
    builds: &mut test::build::Build,
    source: Value,
) -> Result<(PathBuf, Value, Vec<test::Case>), String> {
    let command = builds.program_command(options.case, "kperf");
    let mut program_build = artifacts::build_description(&command, root, source.clone())?;
    let built_program = linux_test::build_runner(command, "kperf")?;
    program_build["original_elf"] = json!(built_program);
    let program = directory.join("program.elf");
    fs::copy(&built_program, &program).map_err(|error| error.to_string())?;
    let mut archive = Vec::new();
    let mut images = vec![format!("bin/init={}", program.display())];
    if options.case == "linux" {
        let build_options = BuildOptions {
            target: options.target,
            release: options.release.unwrap_or(false),
            initramfs: Initramfs::External,
            rootfs: None,
            net: false,
        };
        for component in ["linux", "fs", "devmgr"] {
            let path = build_component(options, root, component)?;
            let saved = directory.join(format!("{component}.elf"));
            fs::copy(path, &saved).map_err(|error| error.to_string())?;
            let guest = directory.join(format!("{component}.guest.elf"));
            let mut strip = Command::new("llvm-objcopy");
            strip.arg("--strip-all").arg(&saved).arg(&guest);
            crate::execute(strip)?;
            append_entry(
                &mut archive,
                &format!("bin/{component}"),
                0o100755,
                &fs::read(&guest).map_err(|error| error.to_string())?,
            )?;
            images.push(format!("bin/{component}={}", saved.display()));
        }
        let isa = match options.target {
            Target::Riscv64 => "riscv64",
            Target::LoongArch64 => "loongarch64",
        };
        let guest = linux_test::compile_guest(
            &build_options,
            root,
            &crate::target_directory(root),
            "kperf",
            "linux-perf",
            &["workload.c"],
            isa,
        )?;
        append_entry(&mut archive, "bin/linux-perf", 0o100755, &guest)?;
    }
    let guest_program = directory.join("program.guest.elf");
    let mut strip = Command::new("llvm-objcopy");
    strip.arg("--strip-all").arg(&program).arg(&guest_program);
    crate::execute(strip)?;
    append_entry(
        &mut archive,
        "bin/init",
        0o100755,
        &fs::read(&guest_program).map_err(|error| error.to_string())?,
    )?;
    append_entry(&mut archive, "TRAILER!!!", 0, &[])?;
    let initrd = directory.join("initramfs.cpio");
    fs::write(&initrd, archive).map_err(|error| error.to_string())?;
    let mut command = cargo_command(root.to_path_buf());
    build_std(&mut command);
    command.args([
        "build",
        "--locked",
        "-p",
        "arona-arch",
        "--features",
        "baremetal",
        "--target",
        options.target.triple(),
        "--bin",
        "arch",
        "--message-format=json",
    ]);
    if options.release.unwrap_or(false) {
        command.arg("--release");
    }
    let profile = if options.release.unwrap_or(false) {
        "RELEASE"
    } else {
        "DEV"
    };
    command.env(format!("CARGO_PROFILE_{profile}_DEBUG"), "2");
    command.env(format!("CARGO_PROFILE_{profile}_STRIP"), "none");
    let mut kernel_build = artifacts::build_description(&command, root, source)?;
    let built_kernel = linux_test::build_runner(command, "arch")?;
    kernel_build["original_elf"] = json!(built_kernel);
    let kernel = directory.join("kernel.elf");
    fs::copy(&built_kernel, &kernel).map_err(|error| error.to_string())?;
    options.input.kernel = Some(kernel.clone());
    options.input.initramfs = Some(initrd.clone());
    options.input.images = images;
    options.input.start = Some(boundary(&program, "start")?);
    options.input.end = Some(boundary(&program, "end")?);
    let cases = test::vm::list_with_initrd(options.target, root, &kernel, &initrd, directory)?;
    Ok((
        kernel,
        json!({"program":program_build, "kernel":kernel_build}),
        cases,
    ))
}

fn boundary(program: &Path, name: &str) -> Result<String, String> {
    let output = command_output(
        Command::new("llvm-nm")
            .args(["--defined-only", "--format=posix", "--no-demangle"])
            .arg(program),
    )?;
    let expected = format!("testkit_core::user::{name}");
    let symbols: Vec<_> = output
        .lines()
        .filter_map(|line| {
            let symbol = line.split_whitespace().next()?;
            let decoded = rustc_demangle::try_demangle(symbol).ok()?;
            (format!("{decoded:#}") == expected).then_some(symbol)
        })
        .collect();
    if symbols.len() != 1 {
        return Err(format!(
            "expected one user measurement boundary {expected}, found {}",
            symbols.len()
        ));
    }
    Ok(format!("bin/init:{}", symbols[0]))
}

pub(super) fn fixture(
    options: &mut Options,
    root: &Path,
    directory: &Path,
    case: &str,
) -> Result<(), String> {
    if options.case != "fs" {
        return Ok(());
    }
    options.input.disks.clear();
    let backend = case
        .strip_prefix("kperf::")
        .and_then(|name| name.split_once("::"))
        .map(|(backend, _)| backend)
        .ok_or("missing filesystem backend")?;
    if backend == "tmpfs" {
        return Ok(());
    }
    let disk = directory.join(format!("{backend}.raw"));
    if !disk.exists() {
        let mut command = Command::new("python3");
        command
            .arg(root.join("components/fs/tests/kperf/fixture.py"))
            .arg(backend)
            .arg(&disk);
        crate::execute(command)?;
    }
    options.input.disks.push(disk);
    Ok(())
}

fn build_component(options: &Options, root: &Path, component: &str) -> Result<PathBuf, String> {
    let mut command = cargo_command(root.to_path_buf());
    build_std(&mut command);
    command.args([
        "rustc",
        "--locked",
        "-p",
        &format!("arona-{component}"),
        "--features",
        "baremetal",
        "--target",
        options.target.triple(),
        "--bin",
        component,
        "--message-format=json",
    ]);
    if options.release.unwrap_or(false) {
        command.arg("--release");
    }
    let profile = if options.release.unwrap_or(false) {
        "RELEASE"
    } else {
        "DEV"
    };
    command.env(format!("CARGO_PROFILE_{profile}_DEBUG"), "2");
    command.args(["--", "-Cstrip=none", "-Clink-arg=-zmax-page-size=4096"]);
    linux_test::build_runner(command, component)
}
