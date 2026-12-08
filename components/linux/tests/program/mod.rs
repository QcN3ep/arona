// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

mod service;

use fs::archive::Archive;
use linux::{Control, Error, ExitStatus, Program, elf::Machine};
use runtime::{
    DeviceSet, Handle,
    ipc::{Message, WaitMode},
    process,
};

fn main() {
    let bootstrap = process::bootstrap().unwrap();
    let mut startup = bootstrap.receive(WaitMode::Forever).unwrap();
    assert_eq!(startup.tag, 0);
    assert_eq!(startup.handles().len(), 5);
    let length = startup.words()[0] as usize;
    let archive =
        Archive::new(startup.take_handle(0).unwrap().downcast().unwrap(), length).unwrap();
    let devices = startup
        .take_handle(0)
        .unwrap()
        .downcast::<DeviceSet>()
        .unwrap();
    let kernel_log = startup
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::KernelLog>()
        .unwrap();
    let system = startup
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::SystemInfo>()
        .unwrap();
    let entropy = startup
        .take_handle(0)
        .unwrap()
        .downcast::<runtime::Entropy>()
        .unwrap();
    drop(startup);
    let native = service::read(&archive, "/bin/linux");
    let machine = Machine::from_header(&native).unwrap();
    let fs = service::read(&archive, "/bin/fs");
    let devmgr = service::read(&archive, "/bin/devmgr");
    let net = service::read(&archive, "/bin/net");
    let (_devices, device_service) = service::devices(&devmgr, machine, &devices);
    let (_filesystem, mounts, files) = service::filesystem(archive, &fs, machine);
    let reserved = service::mount(&mounts, &device_service);
    mounts
        .mount_tmpfs(b"/tmp", 64 * 1024, service::deadline())
        .unwrap();
    mounts
        .mount_hugepages_with_capacity(b"/dev/hugepages", 64 * 1024 * 1024, service::deadline())
        .unwrap();
    mounts
        .mount_tmpfs(b"/dev/shm", 2 * 1024 * 1024, service::deadline())
        .unwrap();
    mount_target_bounds(&mounts, &files);
    let (_linux, channel) = service::launch(&native, machine, linux::service::REQUIRED_RIGHTS);
    let mut services = service::resources(
        &device_service,
        &kernel_log,
        &system,
        &entropy,
        Some(reserved),
    );
    let (_net, net_channel) = service::launch(
        &net,
        machine,
        process::REQUIRED_RIGHTS
            | runtime::Rights::CREATE_EVENT
            | runtime::Rights::CREATE_PORT
            | runtime::Rights::CREATE_CHANNEL
            | runtime::Rights::CREATE_THREAD,
    );
    let net = net::Control::start(
        process::task(),
        net_channel,
        services.entropy.take().map_or_else(
            || {
                net::EntropySource::Kernel(
                    entropy
                        .try_clone(runtime::Rights::READ | runtime::Rights::TRANSFER)
                        .unwrap(),
                )
            },
            net::EntropySource::Device,
        ),
        service::deadline(),
    )
    .unwrap();
    services.entropy = service::resources(
        &device_service,
        &kernel_log,
        &system,
        &entropy,
        Some(reserved),
    )
    .entropy;
    services.net = Some(alloc::rc::Rc::new(net.connect().unwrap()));
    let (linux_files, mount_control) = mounts.connect_with_mounts(service::deadline()).unwrap();
    services.mounts = Some(mount_control);
    let linux = Control::start_with_services(
        process::task(),
        channel,
        linux_files,
        services,
        service::deadline(),
    )
    .unwrap();
    let console = console(&devices);
    let output = || {
        devmgr::uart::Session::open(
            process::task(),
            &device_service,
            console,
            devmgr::uart::Access::Output,
        )
        .unwrap()
    };
    loop_block(&linux, &output);
    vfs(&linux, &output);
    sockets(&linux, &output);
    mqueue(&linux, &output);
    socket_memory(&linux, &files, &output);
    filesystem(&linux, &output);
    execution(&linux, &output);
    layouts(&linux, &output);
    malformed(&linux, &output);
    writable(&linux, &files, &output);
    tmpfs(&files, &mounts);
    fs_misc(&linux, &files, &output);
    shared_memory(&linux, &output);
    let status = linux
        .start_run(
            Program {
                path: b"/bin/linux-file-shm",
                arguments: &[b"/bin/linux-file-shm"],
                environment: &[],
                mount: false,
            },
            output(),
        )
        .unwrap()
        .wait(WaitMode::Forever)
        .unwrap();
    assert_eq!(
        status,
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
    block(&linux, &device_service, &output);
    terminal(&linux, &output, &device_service, console);
    mounts.unmount(b"/var", service::deadline()).unwrap();
    let output = output();
    output.write_all(b"Linux program tests passed\n").unwrap();
    output.flush().unwrap();
    drop(output);
    drop(linux);
    _linux.wait();
    drop(net);
    _net.wait();
    drop(files);
    drop(mounts);
    _filesystem.wait();
    drop(device_service);
    _devices.wait();
    bootstrap
        .send(&mut Message::new(73, &[37, 41]).unwrap(), WaitMode::Forever)
        .unwrap();
}

fn tmpfs(files: &fs::Client<'_>, mounts: &fs::Control<'_>) {
    let until = service::deadline();
    let before = files.statfs(b"/tmp", until).unwrap();
    let file = files.create_bytes(b"/tmp/native", until).unwrap();
    file.write_at(0, b"temporary", until).unwrap();
    file.truncate(64 * 1024, until).unwrap();
    assert_eq!(
        file.write_at(64 * 1024, b"x", until),
        Err(fs::Error::NoSpace)
    );
    assert_eq!(file.metadata(until).unwrap().size, 64 * 1024);
    assert_eq!(files.statfs(b"/tmp", until).unwrap().free_blocks, 0);
    drop(file);
    files.unlink_bytes(b"/tmp/native", until).unwrap();
    assert_eq!(
        files.statfs(b"/tmp", until).unwrap().free_blocks,
        before.free_blocks
    );
    mounts
        .mount_tmpfs(b"/allocation", 8 * 1024 * 1024, until)
        .unwrap();
    let file = files.create_bytes(b"/allocation/file", until).unwrap();
    assert_eq!(
        file.truncate(2 * 1024 * 1024 * 1024, until),
        Err(fs::Error::NoSpace)
    );
    assert_eq!(file.metadata(until).unwrap().size, 0);
    let statistics = files.statfs(b"/allocation", until).unwrap();
    assert_eq!(statistics.free_blocks, statistics.blocks);
    file.write_at(0, b"alive", until).unwrap();
    assert_eq!(file.metadata(until).unwrap().size, 5);
    drop(file);
    files.unlink_bytes(b"/allocation/file", until).unwrap();
    mounts.unmount(b"/allocation", until).unwrap();
}

fn mount_target_bounds(mounts: &fs::Control<'_>, files: &fs::Client<'_>) {
    let control = mounts.mount_control(service::deadline()).unwrap();
    let until = service::deadline();
    mounts.mount_tmpfs(b"/mount-atomic", 8192, until).unwrap();
    files.mkdir_bytes(b"/mount-atomic/child", until).unwrap();
    control
        .start_mount_tmpfs(b"/mount-atomic/child")
        .unwrap()
        .wait(WaitMode::Until(until))
        .unwrap();
    let file = files
        .create_bytes(b"/mount-atomic/child/alive", until)
        .unwrap();
    file.write_at(0, b"alive", until).unwrap();
    assert_eq!(
        mounts.unmount(b"/mount-atomic", until),
        Err(fs::Error::Busy)
    );
    assert_eq!(
        files
            .metadata(b"/mount-atomic/child/alive", until)
            .unwrap()
            .size,
        5
    );
    drop(file);
    control
        .start_unmount_memory(b"/mount-atomic/child")
        .unwrap()
        .wait(WaitMode::Until(until))
        .unwrap();
    mounts.unmount(b"/mount-atomic", until).unwrap();
    for path in [b"/bin".as_slice(), b"/etc", b"/"] {
        let mut denied = control.start_mount_tmpfs(path).unwrap();
        assert_eq!(
            denied.wait(WaitMode::Until(service::deadline())),
            Err(fs::Error::InvalidRequest)
        );
    }
}

fn sockets(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    output().write_all(b"Linux socket tests started\n").unwrap();
    let run = |mode: &[u8]| {
        linux
            .start_run(
                Program {
                    path: b"/bin/linux-socket",
                    arguments: &[b"/bin/linux-socket", mode],
                    environment: &[],
                    mount: false,
                },
                output(),
            )
            .unwrap_or_else(|error| {
                output()
                    .write_all(alloc::format!("Socket launch {mode:?}: {error:?}\n").as_bytes())
                    .unwrap();
                panic!("failed to launch socket scenario");
            })
    };
    let mut server = run(b"server");
    let mut client = run(b"client");
    for guest in [&mut client, &mut server] {
        let result = guest.wait(WaitMode::Forever);
        if result
            != Ok(ExitStatus {
                code: 42,
                signal: 0,
            })
        {
            output()
                .write_all(alloc::format!("Socket transfer: {result:?}\n").as_bytes())
                .unwrap();
        }
        assert_eq!(
            result.unwrap(),
            ExitStatus {
                code: 42,
                signal: 0
            }
        );
    }
    for mode in [
        b"refused".as_slice(),
        b"fork",
        b"signals",
        b"exec",
        b"lifecycle",
        b"udp",
        b"pair",
        b"options",
        b"ipv6",
        b"proc",
    ] {
        let result = run(mode).wait(WaitMode::Forever);
        if result
            != Ok(ExitStatus {
                code: 42,
                signal: 0,
            })
        {
            output()
                .write_all(alloc::format!("Socket scenario {mode:?}: {result:?}\n").as_bytes())
                .unwrap();
        }
        assert_eq!(
            result.unwrap(),
            ExitStatus {
                code: 42,
                signal: 0
            }
        );
    }
    output().write_all(b"Linux socket tests passed\n").unwrap();
}

fn mqueue(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    output().write_all(b"Linux mqueue tests started\n").unwrap();
    for mode in [
        b"basic".as_slice(),
        b"priority",
        b"block",
        b"notify",
        b"path",
        b"lifecycle",
        b"perm",
        b"sysv",
        b"semaphore",
    ] {
        let result = linux
            .start_run(
                Program {
                    path: b"/bin/linux-mqueue",
                    arguments: &[b"/bin/linux-mqueue", mode],
                    environment: &[],
                    mount: false,
                },
                output(),
            )
            .unwrap()
            .wait(WaitMode::Forever);
        let expected = ExitStatus {
            code: 42,
            signal: 0,
        };
        if result != Ok(expected) {
            let output = output();
            output
                .write_all(alloc::format!("Mqueue scenario {mode:?}: {result:?}\n").as_bytes())
                .unwrap();
            output.flush().unwrap();
        }
        assert_eq!(result.unwrap(), expected);
    }
    output().write_all(b"Linux mqueue tests passed\n").unwrap();
}

fn vfs(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let result = linux
        .start_run(
            Program {
                path: b"/bin/linux-vfs",
                arguments: &[b"/bin/linux-vfs"],
                environment: &[],
                mount: true,
            },
            output(),
        )
        .unwrap()
        .wait(WaitMode::Forever);
    assert_eq!(
        result,
        Ok(ExitStatus {
            code: 42,
            signal: 0
        })
    );
    output().write_all(b"Linux VFS tests passed\n").unwrap();
}

fn socket_memory(
    linux: &Control<'_>,
    files: &fs::Client<'_>,
    output: &impl Fn() -> devmgr::uart::Session,
) {
    let file = files
        .create("/var/linux-socket-memory", service::deadline())
        .unwrap();
    file.write_at(0, &[0], service::deadline()).unwrap();
    let mut guest = linux
        .start_run(
            Program {
                path: b"/bin/linux-socket",
                arguments: &[b"/bin/linux-socket", b"memory"],
                environment: &[],
                mount: false,
            },
            output(),
        )
        .unwrap();
    let phase = |expected| {
        let deadline = service::deadline();
        loop {
            let mut state = [0];
            assert_eq!(file.read_at(0, &mut state, deadline).unwrap(), 1);
            if state == [expected] {
                break;
            }
            assert!(runtime::thread::now_ns().unwrap() < deadline);
            runtime::thread::yield_now().unwrap();
        }
    };
    phase(1);
    // Keep enough real frames for file coordination, but fewer than the whole
    // UDP receive result needs. No allocation failure is injected into services.
    let mut frames = alloc::vec::Vec::new();
    frames.try_reserve_exact(4096).unwrap();
    let spare = process::task().allocate(8, runtime::Rights::READ).unwrap();
    for count in [1024, 64, 16, 1] {
        loop {
            match process::task().allocate(count, runtime::Rights::READ) {
                Ok(allocation) => {
                    assert!(frames.len() < frames.capacity());
                    frames.push(allocation);
                }
                Err(runtime::Error::Kernel(runtime::KernelError::NoMemory)) => break,
                Err(error) => panic!("unexpected allocation error: {error:?}"),
            }
        }
    }
    drop(spare);
    file.write_at(0, &[2], service::deadline()).unwrap();
    phase(3);
    drop(frames);
    file.write_at(0, &[4], service::deadline()).unwrap();
    assert_eq!(
        guest.wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
    files
        .unlink("/var/linux-socket-memory", service::deadline())
        .unwrap();
    output()
        .write_all(b"Linux socket memory tests passed\n")
        .unwrap();
}

fn filesystem(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let result = linux
        .start_run(
            Program {
                path: b"/bin/linux-fs-test",
                arguments: &[b"/bin/linux-fs-test"],
                environment: &[],
                mount: true,
            },
            output(),
        )
        .unwrap()
        .wait(WaitMode::Forever);
    assert_eq!(
        result,
        Ok(ExitStatus {
            code: 42,
            signal: 0
        })
    );
    // The same image launched without the mount capability must not reach the
    // file service, even though its uid is 0.
    let denied = linux
        .start_run(
            Program {
                path: b"/bin/linux-fs-test",
                arguments: &[b"/bin/linux-fs-test", b"denied"],
                environment: &[],
                mount: false,
            },
            output(),
        )
        .unwrap()
        .wait(WaitMode::Forever);
    assert_eq!(
        denied,
        Ok(ExitStatus {
            code: 42,
            signal: 0
        })
    );
    output()
        .write_all(b"Linux filesystem tests passed\n")
        .unwrap();
}

fn writable(
    linux: &Control<'_>,
    files: &fs::Client<'_>,
    output: &impl Fn() -> devmgr::uart::Session,
) {
    for path in [
        b"/var/linux-write".as_slice(),
        b"/var/linux-new",
        b"/var/linux-append",
        b"/var/linux-vector",
        b"/var/linux-stat-link",
        b"/var/linux-stat-symlink",
        b"/var/linux-stat",
    ] {
        match files.unlink_bytes(path, service::deadline()) {
            Ok(()) | Err(fs::Error::NotFound) => {}
            Err(error) => panic!("test cleanup failed: {error:?}"),
        }
    }
    let run = |mode: &[u8]| {
        linux
            .start_run(
                Program {
                    path: b"/bin/linux-test",
                    arguments: &[b"/bin/linux-test", mode],
                    environment: &[b"ARONA_TEST=yes"],
                    mount: false,
                },
                output(),
            )
            .unwrap()
    };
    metadata_fixture(files);
    path_session(files);
    tmpfs_path_session(files);
    for mode in [
        b"log".as_slice(),
        b"metadata".as_slice(),
        b"directory",
        b"path",
        b"FileMappings",
        b"Xremap",
        b"Pipe",
        b"Xterm",
        b"Readiness",
        b"System",
        b"Notifications",
        b"HardwareThreads",
        b"DeadOwner",
        b"Join",
        b"Kin",
        b"Vfork",
        b"Identity",
        b"Wpriority",
        b"Virtual",
        b"Live",
        b"Control",
        b"Exec",
        b"z-pie",
        b"j-interp",
        b"writable",
        b"vector",
        b"hwclock",
    ] {
        let result = run(mode).wait(WaitMode::Forever);
        let expected = ExitStatus {
            code: 42,
            signal: 0,
        };
        if result != Ok(expected) {
            let output = output();
            output
                .write_all(alloc::format!("Linux scenario {mode:?}: {result:?}\n").as_bytes())
                .unwrap();
            output.flush().unwrap();
        }
        assert_eq!(result.unwrap(), expected);
    }
    assert_eq!(
        run(b"MappingBus").wait(WaitMode::Forever).unwrap(),
        ExitStatus { code: 0, signal: 7 }
    );
    assert_eq!(
        files
            .metadata(b"/var/linux-new", service::deadline())
            .unwrap()
            .mode
            & 0o777,
        0o600
    );
    append_records(files, &run);
}

fn fs_misc_fixtures(files: &fs::Client<'_>) {
    for path in [
        b"/var/misc-owner".as_slice(),
        b"/var/misc-group",
        b"/var/misc-other",
        b"/var/misc-exec",
        b"/var/misc-none",
        b"/var/misc-root",
        b"/var/misc-private",
        b"/var/misc-ro",
        b"/var/misc-wo",
        b"/var/misc-dir-root",
        b"/var/misc-exec-root",
        b"/var/misc-create-zero",
        b"/var/misc-create-owned/zero",
        b"/var/misc-create-owned",
        b"/var/misc-rlimit",
        b"/var/misc-send-src",
        b"/var/misc-send-dst",
        b"/var/misc-send-big",
        b"/var/misc-sync",
        b"/var/misc-utimens",
        b"/var/misc-utimens-link",
        b"/var/misc-utimens-owned",
        b"/var/misc-utimens-writable",
        b"/var/misc-compat",
        b"/var/misc-chown-suid1",
        b"/var/misc-chown-suid2",
        b"/var/misc-chown-nosuid",
        b"/var/misc-open-flags",
        b"/var/misc-open-flags-link",
        b"/var/misc-open-flags-sync",
        b"/var/misc-search-link",
        b"/var/misc-search-dir/child",
        b"/var/misc-search-dir",
        b"/var/misc-search-rw/child",
        b"/var/misc-search-rw",
        b"/var/misc-group-dir/item",
        b"/var/misc-group-dir",
        b"/var/misc-group-exec",
    ] {
        match files.unlink_bytes(path, service::deadline()) {
            Ok(()) | Err(fs::Error::NotFound) => {}
            Err(error) => panic!("test cleanup failed: {error:?}"),
        }
    }
    let fixture = |path: &[u8], permissions: u32, uid: u32, gid: u32| {
        let file = files.create_bytes(path, service::deadline()).unwrap();
        let attrs = fs::Attributes {
            permissions,
            uid,
            gid,
            ..fs::Attributes::default()
        };
        file.set_attributes(attrs, service::deadline()).unwrap();
    };
    for (path, permissions, uid, gid) in [
        (b"/var/misc-owner".as_slice(), 0o600, 123, 456),
        (b"/var/misc-group", 0o040, 42, 456),
        (b"/var/misc-other", 0o004, 42, 7),
        (b"/var/misc-exec", 0o755, 123, 456),
        (b"/var/misc-none", 0o000, 42, 7),
        (b"/var/misc-root", 0o600, 0, 0),
        (b"/var/misc-utimens-owned", 0, 123, 456),
        (b"/var/misc-utimens-writable", 0o666, 42, 7),
        (b"/var/misc-wo", 0o222, 0, 0),
        (b"/var/misc-chown-suid1", 0o6755, 10, 20),
        (b"/var/misc-chown-suid2", 0o6744, 11, 21),
        (b"/var/misc-chown-nosuid", 0o6644, 12, 22),
    ] {
        fixture(path, permissions, uid, gid);
    }
    let ro = files
        .create_bytes(b"/var/misc-ro", service::deadline())
        .unwrap();
    ro.write_at(0, b"keep", service::deadline()).unwrap();
    let ro_attrs = fs::Attributes {
        permissions: 0o444,
        uid: 0,
        gid: 0,
        ..fs::Attributes::default()
    };
    ro.set_attributes(ro_attrs, service::deadline()).unwrap();
    files
        .mkdir_bytes(b"/var/misc-dir-root", service::deadline())
        .unwrap();
    let dir_attrs = fs::Attributes {
        permissions: 0o700,
        uid: 0,
        gid: 0,
        ..fs::Attributes::default()
    };
    files
        .open_directory(b"/var/misc-dir-root", service::deadline())
        .unwrap()
        .set_attributes(dir_attrs, service::deadline())
        .unwrap();
    copy_executable(
        files,
        b"/bin/linux-fs-misc",
        b"/var/misc-exec-root",
        0o700,
        0,
        0,
    );
    copy_executable(
        files,
        b"/bin/linux-fs-misc",
        b"/var/misc-group-exec",
        0o010,
        0,
        456,
    );
    files
        .symlink(b"/var/misc-root", b"/var/misc-private", service::deadline())
        .unwrap();
    let dir_fixture = |path: &[u8], permissions: u32, uid: u32, gid: u32| {
        files.mkdir_bytes(path, service::deadline()).unwrap();
        let directory = files.open_directory(path, service::deadline()).unwrap();
        directory
            .set_attributes(
                fs::Attributes {
                    permissions,
                    uid,
                    gid,
                    ..fs::Attributes::default()
                },
                service::deadline(),
            )
            .unwrap();
    };
    dir_fixture(b"/var/misc-create-owned", 0o700, 123, 456);
    dir_fixture(b"/var/misc-search-dir", 0o700, 0, 0);
    fixture(b"/var/misc-search-dir/child", 0o644, 0, 0);
    dir_fixture(b"/var/misc-search-rw", 0o666, 0, 0);
    fixture(b"/var/misc-search-rw/child", 0o644, 0, 0);
    dir_fixture(b"/var/misc-group-dir", 0o010, 0, 456);
    fixture(b"/var/misc-group-dir/item", 0o040, 0, 456);
    files
        .symlink(
            b"/var/misc-search-dir/child",
            b"/var/misc-search-link",
            service::deadline(),
        )
        .unwrap();
}

fn copy_executable(
    files: &fs::Client<'_>,
    source_path: &[u8],
    target_path: &[u8],
    permissions: u32,
    uid: u32,
    gid: u32,
) {
    let source = files.open_bytes(source_path, service::deadline()).unwrap();
    let length = source.size(service::deadline()).unwrap();
    let mut bytes = alloc::vec![0; length];
    let mut offset = 0;
    while offset < length {
        let read = source
            .read_at(offset, &mut bytes[offset..], service::deadline())
            .unwrap();
        assert!(read > 0);
        offset += read;
    }
    let target = files
        .create_bytes(target_path, service::deadline())
        .unwrap();
    let mut written = 0;
    while written < bytes.len() {
        let chunk = target
            .write_at(written, &bytes[written..], service::deadline())
            .unwrap();
        assert!(chunk > 0);
        written += chunk;
    }
    let attrs = fs::Attributes {
        permissions,
        uid,
        gid,
        ..fs::Attributes::default()
    };
    target.set_attributes(attrs, service::deadline()).unwrap();
}

fn fs_misc(
    linux: &Control<'_>,
    files: &fs::Client<'_>,
    output: &impl Fn() -> devmgr::uart::Session,
) {
    fs_misc_fixtures(files);
    for mode in [
        b"access".as_slice(),
        b"groups",
        b"chmod",
        b"chown",
        b"open-access",
        b"path-search",
        b"utimens",
        b"sync",
        b"sendfile",
        b"rlimit",
        b"console",
        b"basic-compat",
        b"futex-wake-op",
        b"open-flags",
        b"epoll",
    ] {
        let result = linux
            .start_run(
                Program {
                    path: b"/bin/linux-fs-misc",
                    arguments: &[b"/bin/linux-fs-misc", mode],
                    environment: &[],
                    mount: false,
                },
                output(),
            )
            .unwrap_or_else(|error| {
                output()
                    .write_all(alloc::format!("Fs misc launch {mode:?}: {error:?}\n").as_bytes())
                    .unwrap();
                panic!("failed to launch filesystem misc scenario");
            })
            .wait(WaitMode::Forever);
        let expected = ExitStatus {
            code: 42,
            signal: 0,
        };
        if result != Ok(expected) {
            let output = output();
            output
                .write_all(
                    alloc::format!("Linux fs misc scenario {mode:?}: {result:?}\n").as_bytes(),
                )
                .unwrap();
            output.flush().unwrap();
        }
        assert_eq!(result.unwrap(), expected);
    }
    output()
        .write_all(b"Linux filesystem misc tests passed\n")
        .unwrap();
}

fn shared_memory(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let run = |mode: &[u8]| {
        linux
            .start_run(
                Program {
                    path: b"/bin/linux-shm",
                    arguments: &[b"/bin/linux-shm", mode],
                    environment: &[],
                    mount: false,
                },
                output(),
            )
            .unwrap()
    };
    let expected = ExitStatus {
        code: 42,
        signal: 0,
    };
    for mode in [
        b"basic".as_slice(),
        b"fork",
        b"lifecycle",
        b"permissions",
        b"mapping",
    ] {
        let result = run(mode).wait(WaitMode::Forever);
        if result != Ok(expected) {
            let output = output();
            output
                .write_all(
                    alloc::format!("Linux scenario shared-memory {mode:?}: {result:?}\n")
                        .as_bytes(),
                )
                .unwrap();
            output.flush().unwrap();
        }
        assert_eq!(result.unwrap(), expected);
    }
    let result = run(b"readonly").wait(WaitMode::Forever);
    let expected = ExitStatus {
        code: 0,
        signal: 11,
    };
    if result != Ok(expected) {
        let output = output();
        output
            .write_all(
                alloc::format!("Linux scenario shared-memory readonly: {result:?}\n").as_bytes(),
            )
            .unwrap();
        output.flush().unwrap();
    }
    assert_eq!(result.unwrap(), expected);
    output()
        .write_all(b"Linux shared memory tests passed\n")
        .unwrap();
}

fn append_records(
    files: &fs::Client<'_>,
    run: &impl Fn(&[u8]) -> runtime::ipc::PendingCall<ExitStatus, (), Error>,
) {
    let append = files
        .create("/var/linux-append", service::deadline())
        .unwrap();
    let mut first = run(b"A");
    let mut second = run(b"B");
    for guest in [&mut first, &mut second] {
        let result = guest.wait(WaitMode::Forever);
        assert_eq!(
            result.unwrap(),
            ExitStatus {
                code: 42,
                signal: 0
            }
        );
    }
    let mut bytes = [0; 1024];
    assert_eq!(
        append.read_at(0, &mut bytes, service::deadline()).unwrap(),
        bytes.len()
    );
    let mut counts = [0; 2];
    for record in bytes.as_chunks::<64>().0 {
        assert!(matches!(record[0], b'A' | b'B'));
        assert!(record.iter().all(|byte| *byte == record[0]));
        counts[usize::from(record[0] - b'A')] += 1;
    }
    assert_eq!(counts, [8, 8]);
}
fn metadata_fixture(files: &fs::Client<'_>) {
    let file = files
        .create("/var/linux-stat", service::deadline())
        .unwrap();
    file.write_at(0, b"test", service::deadline()).unwrap();
    file.set_attributes(
        fs::Attributes {
            permissions: 0o600,
            uid: 123,
            gid: 456,
            accessed: fs::Timestamp {
                seconds: -5,
                nanoseconds: 99,
            },
            modified: fs::Timestamp {
                seconds: 7,
                nanoseconds: 123,
            },
            changed: fs::Timestamp {
                seconds: 9,
                nanoseconds: 321,
            },
        },
        service::deadline(),
    )
    .unwrap();
    files
        .hard_link(
            b"/var/linux-stat",
            b"/var/linux-stat-link",
            service::deadline(),
        )
        .unwrap();
    files
        .symlink(
            b"/var/linux-stat",
            b"/var/linux-stat-symlink",
            service::deadline(),
        )
        .unwrap();
}

fn path_session(files: &fs::Client<'_>) {
    let fs::client::OpenedNode::File(file) = files
        .start_open_at(
            None,
            b"/var/linux-stat-symlink",
            fs::OpenOptions {
                path_only: true,
                write: false,
                create: false,
                exclusive: false,
                truncate: false,
                permissions: 0,
            },
            false,
            false,
        )
        .unwrap()
        .wait(WaitMode::Forever)
        .unwrap()
    else {
        panic!("expected a symbolic link");
    };
    let before = file.metadata(service::deadline()).unwrap();
    assert_eq!(before.mode & 0o170000, 0o120000);
    assert_eq!(
        file.read_at(0, &mut [0; 16], service::deadline()),
        Err(fs::Error::InvalidRequest)
    );
    assert_eq!(
        file.write_at(0, b"x", service::deadline()),
        Err(fs::Error::InvalidRequest)
    );
    assert_eq!(file.metadata(service::deadline()).unwrap(), before);
    assert_eq!(
        file.start_read_link()
            .unwrap()
            .wait(WaitMode::Forever)
            .unwrap(),
        b"/var/linux-stat"
    );
}

fn tmpfs_path_session(files: &fs::Client<'_>) {
    files
        .symlink(b"missing", b"/tmp/link", service::deadline())
        .unwrap();
    let fs::client::OpenedNode::File(file) = files
        .start_open_at(
            None,
            b"/tmp/link",
            fs::OpenOptions {
                path_only: true,
                write: false,
                create: false,
                exclusive: false,
                truncate: false,
                permissions: 0,
            },
            false,
            false,
        )
        .unwrap()
        .wait(WaitMode::Forever)
        .unwrap()
    else {
        panic!("expected a symbolic link");
    };
    let before = file.metadata(service::deadline()).unwrap();
    files
        .unlink_bytes(b"/tmp/link", service::deadline())
        .unwrap();
    let after = file.metadata(service::deadline()).unwrap();
    assert_eq!(after.inode, before.inode);
    assert_eq!(after.links, 0);
    assert_eq!(
        file.start_read_link()
            .unwrap()
            .wait(WaitMode::Forever)
            .unwrap(),
        b"missing"
    );
    assert_eq!(
        file.write_at(0, b"x", service::deadline()),
        Err(fs::Error::InvalidRequest)
    );
    assert_eq!(file.metadata(service::deadline()).unwrap(), after);
}

fn console(devices: &Handle<DeviceSet>) -> u32 {
    let mut cursor = 0;
    loop {
        let id = devices.next(cursor).unwrap().unwrap();
        if devices
            .property(id, "console", "selected", &mut [0; 1])
            .unwrap()
            .is_some()
        {
            return id;
        }
        cursor = id;
    }
}

fn execution(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let start = |mode: &[u8]| {
        linux
            .start_run(
                Program {
                    path: b"/bin/linux-test",
                    arguments: &[b"/bin/linux-test", mode],
                    environment: &[b"ARONA_TEST=yes"],
                    mount: false,
                },
                output(),
            )
            .unwrap()
    };
    let mut first = start(b"normal");
    let mut second = start(b"normal");
    for guest in [&mut first, &mut second] {
        let result = guest.wait(WaitMode::Forever);
        let expected = ExitStatus {
            code: 42,
            signal: 0,
        };
        if result != Ok(expected) {
            let output = output();
            output
                .write_all(alloc::format!("Linux basic scenario: {result:?}\n").as_bytes())
                .unwrap();
            output.flush().unwrap();
        }
        assert_eq!(result.unwrap(), expected);
    }
    assert_eq!(
        start(b"Q").wait(WaitMode::Forever).unwrap(),
        ExitStatus { code: 0, signal: 0 }
    );
    assert_eq!(
        start(b"Y").wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
    let mut fault = start(b"fault");
    let mut survivor = start(b"normal");
    assert_eq!(
        fault.wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 0,
            signal: 11
        }
    );
    assert_eq!(
        survivor.wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
    assert_eq!(
        start(b"readonly").wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 0,
            signal: 11
        }
    );
    assert_eq!(
        start(b"illegal").wait(WaitMode::Forever).unwrap(),
        ExitStatus { code: 0, signal: 4 }
    );
    assert_eq!(
        start(b"exceptions").wait(WaitMode::Forever).unwrap(),
        ExitStatus { code: 0, signal: 5 }
    );
    assert_eq!(
        start(b"group").wait(WaitMode::Forever).unwrap(),
        ExitStatus {
            code: 43,
            signal: 0
        }
    );
    for mode in [
        b"shrunk".as_slice(),
        b"xheap",
        b"0-none-read",
        b"1-unmapped",
        b"2-readonly",
        b"3-nonexec",
        b"4-none-write",
        b"5-none-execute",
    ] {
        assert_eq!(
            start(mode).wait(WaitMode::Forever).unwrap(),
            ExitStatus {
                code: 0,
                signal: 11
            }
        );
    }
}

fn layouts(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    for path in [
        b"/bin/linux-compact".as_slice(),
        b"/bin/linux-writable-code",
        b"/bin/linux-separate-headers",
    ] {
        assert_eq!(
            linux
                .run(
                    Program {
                        path,
                        arguments: &[path, b"normal"],
                        environment: &[b"ARONA_TEST=yes"],
                        mount: false,
                    },
                    output(),
                    WaitMode::Forever
                )
                .unwrap(),
            ExitStatus {
                code: 42,
                signal: 0
            }
        );
    }
    // The shebang interpreter receives its option, the script path, and the original argument.
    assert_eq!(
        linux
            .run(
                Program {
                    path: b"/bin/linux-script",
                    arguments: &[b"/bin/linux-script", b"tail"],
                    environment: &[b"ARONA_TEST=yes"],
                    mount: false,
                },
                output(),
                WaitMode::Forever
            )
            .unwrap(),
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
}

fn malformed(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let paths: &[&[u8]] = &[
        b"/bin/linux-truncated",
        b"/bin/linux-foreign",
        b"/bin/linux-empty-script",
        b"/bin/linux-script-loop",
    ];
    for path in paths {
        assert_eq!(
            linux.run(
                Program {
                    path,
                    arguments: &[path, b"normal"],
                    environment: &[b"ARONA_TEST=yes"],
                    mount: false,
                },
                output(),
                WaitMode::Forever
            ),
            Err(Error::InvalidExecutable)
        );
    }
    assert_eq!(
        linux
            .run(
                Program {
                    path: b"/bin/linux-test",
                    arguments: &[b"/bin/linux-test", b"normal"],
                    environment: &[b"ARONA_TEST=yes"],
                    mount: false,
                },
                output(),
                WaitMode::Forever
            )
            .unwrap(),
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
}

fn terminal(
    linux: &Control<'_>,
    output: &impl Fn() -> devmgr::uart::Session,
    service: &Handle<runtime::Channel>,
    console: u32,
) {
    let input = devmgr::uart::Session::open(
        process::task(),
        service,
        console,
        devmgr::uart::Access::InputOutput,
    )
    .unwrap();
    let status = linux
        .start_run_with_input(
            Program {
                path: b"/bin/linux-test",
                arguments: &[b"/bin/linux-test", b"Terminal"],
                environment: &[b"ARONA_TEST=yes"],
                mount: false,
            },
            output(),
            input,
        )
        .unwrap()
        .wait(WaitMode::Forever)
        .unwrap();
    if status
        != (ExitStatus {
            code: 42,
            signal: 0,
        })
    {
        let output = output();
        output
            .write_all(alloc::format!("Linux terminal status: {status:?}\n").as_bytes())
            .unwrap();
        output.flush().unwrap();
    }
    assert_eq!(
        status,
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
}

fn loop_block(linux: &Control<'_>, output: &impl Fn() -> devmgr::uart::Session) {
    let status = linux
        .run(
            Program {
                path: b"/bin/linux-block",
                arguments: &[b"/bin/linux-block", b"loop"],
                environment: &[],
                mount: true,
            },
            output(),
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
    output()
        .write_all(b"Linux loop block tests passed\n")
        .unwrap();
}

fn block(
    linux: &Control<'_>,
    devices: &Handle<runtime::Channel>,
    output: &impl Fn() -> devmgr::uart::Session,
) {
    let mut count = 0;
    let mut after = 0;
    while let Some(id) = devmgr::device::next(
        devices,
        devmgr::device::DriverKind::Block,
        after,
        service::deadline(),
    )
    .unwrap()
    {
        count += 1;
        after = id;
    }
    if count < 2 {
        output()
            .write_all(b"Skipping Linux block tests: need a partitioned test disk\n")
            .unwrap();
        return;
    }
    let status = linux
        .start_run(
            Program {
                path: b"/bin/linux-block",
                arguments: &[b"/bin/linux-block"],
                environment: &[],
                mount: false,
            },
            output(),
        )
        .unwrap()
        .wait(WaitMode::Forever)
        .unwrap();
    if status
        != (ExitStatus {
            code: 42,
            signal: 0,
        })
    {
        output()
            .write_all(alloc::format!("Linux scenario Block: {status:?}\n").as_bytes())
            .unwrap();
        output().flush().unwrap();
    }
    assert_eq!(
        status,
        ExitStatus {
            code: 42,
            signal: 0
        }
    );
    output().write_all(b"Linux block tests passed\n").unwrap();
}
