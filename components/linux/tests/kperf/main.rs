// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![forbid(unsafe_code)]
#![feature(custom_test_frameworks)]
#![test_runner(run)]

extern crate alloc;

#[path = "../support/service.rs"]
mod service;

use fs::archive::Archive;
use linux::{Control, ExitStatus, Program, elf::Machine};
use runtime::{ipc::WaitMode, process};
use testkit::{kperf, perf::Perf};

/// Launch a fixed workload with an active interval timer.
fn measure(perf: &mut Perf, operation: &[u8]) {
    let task = process::task();
    let (frames, length) = testkit::user::take_archive();
    let archive = Archive::new(frames, length).unwrap();
    let native = service::read(&archive, "/bin/linux");
    let machine = Machine::from_header(&native).unwrap();
    let filesystem = service::read(&archive, "/bin/fs");
    let driver = service::read(&archive, "/bin/devmgr");
    let devices = testkit::user::devices();
    let (device_task, device) = service::devices(&driver, machine, devices);
    let (fs_task, mounts, files) = service::filesystem(archive, &filesystem, machine);
    mounts.mount_tmpfs(b"/tmp", 0, service::deadline()).unwrap();
    let (linux_task, channel) = service::launch(&native, machine, linux::service::REQUIRED_RIGHTS);
    let linux = Control::start(task, channel, files, service::deadline()).unwrap();
    let mut cursor = 0;
    let uart = loop {
        let id = devices.next(cursor).unwrap().expect("missing console");
        if devices
            .property(id, "console", "selected", &mut [0; 1])
            .unwrap()
            .is_some()
        {
            break id;
        }
        cursor = id;
    };
    perf.iter(|| {
        let output =
            devmgr::uart::Session::open(task, &device, uart, devmgr::uart::Access::Output).unwrap();
        let status = linux
            .run(
                Program {
                    path: b"/bin/linux-perf",
                    arguments: &[b"/bin/linux-perf", operation],
                    environment: &[],
                    mount: false,
                },
                output,
                WaitMode::Until(service::deadline()),
            )
            .unwrap();
        assert_eq!(
            status,
            ExitStatus {
                code: 42,
                signal: 0
            }
        );
    });
    drop(linux);
    linux_task.wait();
    drop(mounts);
    fs_task.wait();
    drop(device);
    device_task.wait();
}

#[kperf]
fn nanosleep_64(perf: &mut Perf) {
    measure(perf, b"nanosleep");
}

#[kperf]
fn futex_timeout_64(perf: &mut Perf) {
    measure(perf, b"futex");
}

#[kperf]
fn getppid_alarm_256(perf: &mut Perf) {
    measure(perf, b"getppid");
}
#[kperf]
fn getppid_alarm_4096(perf: &mut Perf) {
    measure(perf, b"Getppid");
}
#[kperf]
fn zero_read_alarm_256(perf: &mut Perf) {
    measure(perf, b"read");
}
#[kperf]
fn null_write_alarm_256(perf: &mut Perf) {
    measure(perf, b"write");
}

#[kperf]
fn anonymous_sparse_256(perf: &mut Perf) {
    measure(perf, b"mmap");
}
#[kperf]
fn heap_step_256(perf: &mut Perf) {
    measure(perf, b"heap");
}
#[kperf]
fn fork_exit_16(perf: &mut Perf) {
    measure(perf, b"fork");
}
#[kperf]
fn fork_exec_arguments_16(perf: &mut Perf) {
    measure(perf, b"exec");
}

#[kperf]
fn file_read_1mib(perf: &mut Perf) {
    measure(perf, b"data");
}
#[kperf]
fn file_write_1mib(perf: &mut Perf) {
    measure(perf, b"overwrite");
}
#[kperf]
fn file_stat_256(perf: &mut Perf) {
    measure(perf, b"stat");
}

#[kperf]
fn clone_exit_64(perf: &mut Perf) {
    measure(perf, b"thread");
}

#[kperf]
fn file_seek_read_256(perf: &mut Perf) {
    measure(perf, b"Lseek");
}
#[kperf]
fn file_copy_64kib_16(perf: &mut Perf) {
    measure(perf, b"Copy");
}
#[kperf]
fn file_mmap_512kib_16(perf: &mut Perf) {
    measure(perf, b"Mmap");
}
#[kperf]
fn file_open_close_128(perf: &mut Perf) {
    measure(perf, b"Open");
}
#[kperf]
fn anonymous_dense_1mib_16(perf: &mut Perf) {
    measure(perf, b"Allocate");
}
#[kperf]
fn anonymous_discard_64kib_256(perf: &mut Perf) {
    measure(perf, b"Discard");
}
#[kperf]
fn signal_return_128(perf: &mut Perf) {
    measure(perf, b"Signal");
}
#[kperf]
fn select_100_256(perf: &mut Perf) {
    measure(perf, b"Poll");
}
#[kperf]
fn pipe_pingpong_128(perf: &mut Perf) {
    measure(perf, b"Relay");
}

fn run(cases: &[&testkit::Case]) {
    testkit::user::run(cases, process::bootstrap().unwrap());
}
