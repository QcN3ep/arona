// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::rc::Rc;

use devmgr::{
    block::{self, Block, Session},
    device::DeviceDescription,
};
use fs::{Error, FileSystem, ReadAt, block::Disk, ext4::Ext4};
use runtime::{
    DeviceSet, ObjectType, Rights,
    ipc::{Message, WaitMode},
    process, thread,
};

const SLICE: u64 = 16 * 1024 * 1024;
const MODERN: u64 = 256 * 1024 * 1024;
const WINDOW: u64 = 2;
const WINDOW_CONTIGUOUS: u64 = 2;

fn main() {
    let bootstrap = process::bootstrap().unwrap();
    let devices = bootstrap
        .receive(WaitMode::Poll)
        .unwrap()
        .take_handle(0)
        .unwrap()
        .downcast::<DeviceSet>()
        .unwrap();
    archive_metadata();
    let mut cursor = 0;
    let mut tested = false;
    while let Some(id) = devices.next(cursor).unwrap() {
        cursor = id;
        let device = DeviceDescription::new(&devices, id).unwrap();
        let Some(configuration) = block::probe(&device).unwrap() else {
            continue;
        };
        let grant = devices
            .claim_group(
                device.info().group.unwrap(),
                ObjectType::Device.supported_rights(),
            )
            .unwrap();
        let domain = grant
            .create_dma(id, ObjectType::DmaDomain.supported_rights())
            .unwrap();
        let event = process::task()
            .event(ObjectType::Event.supported_rights())
            .unwrap();
        let block = match Block::new(configuration, &grant, &domain, &event, process::task()) {
            Ok(block) => block,
            Err(devmgr::Error::Unsupported) => continue,
            Err(error) => panic!("block initialization failed: {error:?}"),
        };
        drop(block);
        let rights = Rights::READ_WRITE | Rights::WAIT;
        let (control, server) = process::task().channel(rights, rights).unwrap();
        let worker = thread::spawn(move || {
            let mut block =
                Block::new(configuration, &grant, &domain, &event, process::task()).unwrap();
            block::service::run(&mut block, &event, &server, id).unwrap();
            domain.revoke().unwrap();
        })
        .unwrap();
        let session = Session::open(process::task(), &control, id).unwrap();
        let disk = Rc::new(Disk::new(process::task(), session).unwrap());
        exercise(&disk);
        let writable =
            !disk.read_only() && disk.capacity() >= 8 * SLICE && disk.capacity() != MODERN;
        drop(disk);
        if writable {
            mount_service(&control, id);
        }
        drop(control);
        worker.join().unwrap();
        tested = true;
    }
    assert!(tested);
    bootstrap
        .send(&mut Message::new(73, &[2]).unwrap(), WaitMode::Forever)
        .unwrap();
}

fn exercise(disk: &Rc<Disk>) {
    if matches!(disk.capacity(), 20971520 | 25165824) {
        small_block_volume(disk);
    } else if disk.capacity() == MODERN {
        modern_volume(disk);
    } else if disk.read_only() {
        read_only(disk);
    } else if disk.capacity() == SLICE {
        if !persisted(disk) {
            large_disk_request(disk);
            read_volume(disk);
            write_volume(disk);
            metadata_volume(disk);
            large_write(disk);
            large_sparse_file(disk);
            persistence(disk);
        }
    } else if matches!(disk.capacity() / SLICE, 2 | 3 | 5) {
        failure(disk);
    } else if disk.capacity() == 4 * SLICE {
        assert!(matches!(
            Ext4::mount(Rc::clone(disk), 0, volume_length(disk)),
            Err(Error::InvalidData)
        ));
        let mut bytes = [0; 4096];
        disk.read(0, &mut bytes).unwrap();
        assert_eq!(&bytes[1082..1084], &[0, 0]);
    } else if disk.capacity() == 6 * SLICE {
        assert!(matches!(
            Ext4::mount(Rc::clone(disk), 0, volume_length(disk)),
            Err(Error::Io)
        ));
        failure(disk);
    } else {
        if !persisted(disk) {
            read_volume(disk);
            write_volume(disk);
            metadata_volume(disk);
            persistence(disk);
            dirty_volume(disk);
            recover_orphan(disk);
            no_journal(disk);
            large_write(disk);
        }
        for index in 1..7 {
            assert!(
                Ext4::mount(Rc::clone(disk), index * SLICE, SLICE).is_err(),
                "corrupt volume {index}"
            );
        }
    }
}

fn large_sparse_file(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, SLICE).unwrap();
    let file = filesystem.create(b"/sparse-large").unwrap();
    let offset = (1usize << 32) + 4093;
    file.write_at(offset, b"large file").unwrap();
    assert_eq!(file.len(), offset + 10);
    let mut bytes = [0; 11];
    file.read_at(offset - 1, &mut bytes).unwrap();
    assert_eq!(&bytes, b"\0large file");
    file.truncate(offset + 20).unwrap();
    file.fsync().unwrap();
    drop(file);
    let file = filesystem.open_bytes(b"/sparse-large").unwrap();
    assert_eq!(file.len(), offset + 20);
    file.truncate(0).unwrap();
    drop(file);
    filesystem.unlink(b"/sparse-large").unwrap();
}

fn large_disk_request(disk: &Disk) {
    let mut bytes = alloc::vec![0; 68 * 1024];
    disk.read(0, &mut bytes).unwrap();
    let mut tail = [0; 4096];
    disk.read(64 * 1024, &mut tail).unwrap();
    assert_eq!(&bytes[64 * 1024..], &tail);
    disk.write(0, &bytes).unwrap();
    let mut result = alloc::vec![0; bytes.len()];
    disk.read(0, &mut result).unwrap();
    assert_eq!(bytes, result);
}

fn volume_length(disk: &Disk) -> u64 {
    if disk.capacity() == MODERN {
        MODERN
    } else {
        SLICE
    }
}

fn small_block_volume(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, SLICE).unwrap();
    let content: alloc::vec::Vec<_> = (0..9000).map(|index| (index % 239) as u8).collect();
    if filesystem.metadata(b"/small").is_err() {
        directory_operations(&filesystem);
        let file = filesystem.create(b"/small").unwrap();
        file.write_at(1021, &content).unwrap();
        filesystem.hard_link(b"/small", b"/small-alias").unwrap();
        filesystem
            .rename(b"/small-alias", b"/small-renamed")
            .unwrap();
        filesystem.unlink(b"/small-renamed").unwrap();
    }
    let file = filesystem.open("/small").unwrap();
    assert_eq!(file.metadata().unwrap().links, 1);
    let mut bytes = alloc::vec![0; content.len()];
    file.read_exact_at(1021, &mut bytes).unwrap();
    assert_eq!(bytes, content);
    drop(file);
    filesystem.unmount().unwrap();
    let filesystem = Ext4::mount(Rc::clone(disk), 0, SLICE).unwrap();
    let file = filesystem.open("/small").unwrap();
    file.read_exact_at(1021, &mut bytes).unwrap();
    assert_eq!(bytes, content);
    drop(file);
    filesystem.unmount().unwrap();
}

fn modern_volume(disk: &Rc<Disk>) {
    if persisted(disk) {
        return;
    }
    read_volume(disk);
    metadata_volume(disk);
    let filesystem = Ext4::mount(Rc::clone(disk), 0, MODERN).unwrap();
    assert_eq!(filesystem.read_dir(b"/indexed").unwrap().len(), 600);
    let file = filesystem.open("/indexed/entry-0042").unwrap();
    let mut text = [0; 7];
    file.read_exact_at(0, &mut text).unwrap();
    assert_eq!(&text, b"item 42");
    drop(file);
    filesystem
        .rename(b"/indexed/entry-0042", b"/indexed/changed")
        .unwrap();
    filesystem
        .hard_link(b"/indexed/changed", b"/indexed/alias")
        .unwrap();
    filesystem
        .symlink(b"changed", b"/indexed/symbolic")
        .unwrap();
    drop(filesystem.create(b"/indexed/temporary").unwrap());
    filesystem.unlink(b"/indexed/temporary").unwrap();
    filesystem.unlink(b"/indexed/alias").unwrap();
    filesystem.unlink(b"/indexed/symbolic").unwrap();
    assert_eq!(filesystem.read_dir(b"/indexed").unwrap().len(), 600);
    let file = filesystem.open("/data/tree").unwrap();
    file.write_at(4096 * 4 + 3, b"tree").unwrap();
    drop(file);
    filesystem.mkdir(b"/allocation").unwrap();
    let before = filesystem.statistics().unwrap();
    for index in 0..80 {
        let path = alloc::format!("/allocation/file-{index}");
        drop(filesystem.create(path.as_bytes()).unwrap());
    }
    assert_eq!(
        filesystem.statistics().unwrap().free_files + 80,
        before.free_files
    );
    let file = filesystem.open("/allocation/file-79").unwrap();
    let bytes = alloc::vec![0x5a; 64 * 1024];
    for offset in (0..8 * 1024 * 1024).step_by(bytes.len()) {
        assert_eq!(file.write_at(offset, &bytes).unwrap(), bytes.len());
    }
    for offset in [0, 4 * 1024 * 1024, 8 * 1024 * 1024 - bytes.len()] {
        let mut output = alloc::vec![0; bytes.len()];
        file.read_exact_at(offset, &mut output).unwrap();
        assert_eq!(output, bytes);
    }
    file.truncate(4096).unwrap();
    drop(file);
    for index in 0..80 {
        let path = alloc::format!("/allocation/file-{index}");
        filesystem.unlink(path.as_bytes()).unwrap();
    }
    assert_eq!(
        filesystem.statistics().unwrap().free_files,
        before.free_files
    );
    filesystem.unlink(b"/allocation").unwrap();
    filesystem.unmount().unwrap();
    let filesystem = Ext4::mount(Rc::clone(disk), 0, MODERN).unwrap();
    assert_eq!(filesystem.read_dir(b"/indexed").unwrap().len(), 600);
    let changed = filesystem.open("/indexed/changed").unwrap();
    let mut text = [0; 7];
    changed.read_exact_at(0, &mut text).unwrap();
    assert_eq!(&text, b"item 42");
    drop(changed);
    filesystem.unmount().unwrap();
    persistence(disk);
}

fn read_volume(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    let file = filesystem.open("/data/message").unwrap();
    assert_eq!(file.len(), 12000);
    assert_eq!(file.metadata().unwrap().blocks, 24);
    if disk.capacity() == MODERN {
        file.set_attributes(file.metadata().unwrap().attributes())
            .unwrap();
        assert_eq!(file.metadata().unwrap().blocks, 24);
    }
    let mut bytes = alloc::vec![0; file.len()];
    assert_eq!(file.read_at(0, &mut bytes).unwrap(), bytes.len());
    for (index, byte) in bytes.iter().enumerate() {
        assert_eq!(*byte, (index % 251) as u8);
    }
    let mut tail = [0; 13];
    assert_eq!(file.read_at(11997, &mut tail).unwrap(), 3);
    assert_eq!(file.read_at(12000, &mut tail).unwrap(), 0);
    assert!(matches!(filesystem.open("/data"), Err(Error::IsDirectory)));
    assert!(matches!(filesystem.open("/missing"), Err(Error::NotFound)));
    assert!(matches!(
        filesystem.open("/../data/message"),
        Err(Error::InvalidRequest)
    ));
    let sparse = filesystem.open("/data/sparse").unwrap();
    let mut hole = [1; 4096];
    sparse.read_exact_at(4096, &mut hole).unwrap();
    assert_eq!(hole, [0; 4096]);
    let tree = filesystem.open("/data/tree").unwrap();
    let mut zeros = alloc::vec![1; tree.len()];
    tree.read_exact_at(0, &mut zeros).unwrap();
    assert!(zeros.iter().all(|byte| *byte == 0));
    let file = filesystem.open_bytes(b"/data/\xff").unwrap();
    file.read_exact_at(0, &mut tail[..3]).unwrap();
    assert_eq!(&tail[..3], b"raw");
}

fn start_service() -> (fs::Control<'static>, thread::JoinHandle<()>) {
    let (channel, server) = process::task()
        .channel(
            Rights::READ_WRITE | Rights::WAIT,
            Rights::READ | Rights::WAIT,
        )
        .unwrap();
    let worker = thread::Builder::new()
        .spawn(move || fs::service::run(process::task(), server).unwrap())
        .unwrap();
    let mut archive = [b'0'; 124];
    archive[..6].copy_from_slice(b"070701");
    archive[94..102].copy_from_slice(b"0000000b");
    archive[110..121].copy_from_slice(b"TRAILER!!!\0");
    archive[121..].fill(0);
    let mut frames = process::task()
        .allocate(1, Rights::READ_WRITE | Rights::TRANSFER)
        .unwrap();
    frames.write(0, &archive).unwrap();
    let control =
        fs::Control::start(process::task(), channel, frames, archive.len(), deadline()).unwrap();
    (control, worker)
}

fn mount_service(device: &runtime::Handle<runtime::Channel>, id: u32) {
    let (control, worker) = start_service();
    let client = control.connect(deadline()).unwrap();
    control
        .mount(
            b"/var",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SLICE,
            deadline(),
        )
        .unwrap();
    let file = client
        .start_open(b"/var/data/message")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let root = client
        .start_volume(0)
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap()
        .unwrap();
    assert_eq!(root.path, b"/");
    assert_eq!(root.root, client.metadata(b"/", deadline()).unwrap());
    assert_eq!(root.statistics, client.statfs(b"/", deadline()).unwrap());
    let mounted = client
        .start_volume(1)
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap()
        .unwrap();
    assert_eq!(mounted.path, b"/var");
    assert_eq!(mounted.root, client.metadata(b"/var", deadline()).unwrap());
    assert_eq!(
        mounted.statistics,
        client.statfs(b"/var", deadline()).unwrap()
    );
    assert!(
        client
            .start_volume(usize::MAX)
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .is_none()
    );
    service_reads(&file);
    shared_windows(&client);
    sparse_windows(&client);
    let statistics = client.statfs(b"/var/data/message", deadline()).unwrap();
    assert_eq!(statistics.kind, 0xef53);
    assert_eq!(statistics.block_size, 4096);
    assert_eq!(statistics.blocks * statistics.block_size, SLICE);
    assert!(statistics.available_blocks <= statistics.free_blocks);
    assert!(statistics.free_blocks < statistics.blocks);
    assert_eq!(
        file.start_statistics()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        statistics
    );
    assert_ne!(
        client.statfs(b"/", deadline()).unwrap().device,
        statistics.device
    );
    assert_eq!(
        client.statfs(b"/var/missing", deadline()),
        Err(Error::NotFound)
    );
    let mut bytes = [0; 32];
    assert!(matches!(
        control.unmount(b"/var", deadline()),
        Err(Error::Busy)
    ));
    let raw = client.open_bytes(b"/var/data/\xff", deadline()).unwrap();
    assert_eq!(raw.read_at(0, &mut bytes, deadline()).unwrap(), 3);
    assert_eq!(&bytes[..3], b"raw");
    service_metadata(&client);
    service_writes(&client);
    cache_coherence(&client, b"/var/cache-file");
    cache_writeback(&client);
    mapped_capacity(&control, &client);
    memory_volumes(&control, &client);
    drop(raw);
    drop(file);
    control.unmount(b"/var", deadline()).unwrap();
    assert!(
        client
            .start_volume(1)
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        client.open("/var/data/message", deadline()),
        Err(Error::NotFound)
    ));
    mount_control_block(&control, &client, device, id);
    mount_file_image(&control, device, id);
    drop(client);
    drop(control);
    worker.join().unwrap();
}

fn mount_control_block(
    control: &fs::Control<'_>,
    client: &fs::Client<'_>,
    device: &runtime::Handle<runtime::Channel>,
    id: u32,
) {
    let until = deadline();
    control.mount_tmpfs(b"/tmp", 0, until).unwrap();
    client.mkdir("/tmp/ext4", until).unwrap();
    let mounts = control.mount_control(until).unwrap();
    assert_eq!(
        mounts.mount_block(
            b"/tmp/ext4",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SLICE,
            Some(fs::BlockFsType::Fat32),
            until,
        ),
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        mounts.mount_block(
            b"/",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SLICE,
            Some(fs::BlockFsType::Ext4),
            until,
        ),
        Err(Error::InvalidRequest)
    );
    mounts
        .mount_block(
            b"/tmp/ext4",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SLICE,
            Some(fs::BlockFsType::Ext4),
            until,
        )
        .unwrap();
    let file = client.create("/tmp/ext4/mount-control.txt", until).unwrap();
    file.write_at(0, b"mount-control", until).unwrap();
    drop(file);
    let check = client.open("/tmp/ext4/mount-control.txt", until).unwrap();
    let mut data = [0; 13];
    assert_eq!(check.read_at(0, &mut data, until).unwrap(), 13);
    assert_eq!(&data, b"mount-control");
    drop(check);
    client.unlink("/tmp/ext4/mount-control.txt", until).unwrap();
    mounts.unmount(b"/tmp/ext4", until).unwrap();
    assert_eq!(
        client.open("/tmp/ext4/data/message", until).err(),
        Some(Error::NotFound)
    );
    client.unlink("/tmp/ext4", until).unwrap();
    control.unmount(b"/tmp", until).unwrap();
}

fn mount_file_image(
    control: &fs::Control<'_>,
    device: &runtime::Handle<runtime::Channel>,
    id: u32,
) {
    let (files, mounts) = control.connect_with_mounts(deadline()).unwrap();
    control
        .mount_tmpfs(b"/images", SLICE as usize + 4 * 1024 * 1024, deadline())
        .unwrap();
    files.mkdir_bytes(b"/images/volume", deadline()).unwrap();
    files.mkdir_bytes(b"/images/other", deadline()).unwrap();
    let image = files.create("/images/backing", deadline()).unwrap();
    let range = 512..512 + SLICE;
    image.truncate(range.end as usize, deadline()).unwrap();
    let disk = Disk::new(
        process::task(),
        Session::open(process::task(), device, id).unwrap(),
    )
    .unwrap();
    let mut buffer = alloc::vec![0; 64 * 1024];
    for offset in (0..SLICE).step_by(buffer.len()) {
        disk.read(offset, &mut buffer).unwrap();
        if buffer.iter().any(|&byte| byte != 0) {
            let stored = image
                .write_at((range.start + offset) as usize, &buffer, deadline())
                .unwrap();
            assert_eq!(stored, buffer.len());
        }
    }
    drop(disk);
    files.unlink("/images/backing", deadline()).unwrap();
    let mount = |target: &[u8], read_only| {
        let (mut request, lifetime) = mounts.start_mount_image(
            &files,
            &image,
            target,
            range.clone(),
            fs::BlockFsType::Ext4,
            read_only,
        )?;
        request.wait(WaitMode::Until(deadline()))?;
        Ok::<_, Error>(lifetime)
    };
    let lifetime = mount(b"/images/volume", false).unwrap();
    assert_eq!(mount(b"/images/other", false).err(), Some(Error::Busy));
    let file = files.create("/images/volume/inner", deadline()).unwrap();
    assert_eq!(
        file.write_at(0, b"stored inside the image", deadline())
            .unwrap(),
        23
    );
    drop(file);
    mounts.unmount(b"/images/volume", deadline()).unwrap();
    runtime::ipc::wait_many(
        &[runtime::ipc::WaitItem::new(
            &lifetime,
            runtime::ipc::PEER_CLOSED,
        )],
        WaitMode::Poll,
    )
    .unwrap();
    let _lifetime = mount(b"/images/other", true).unwrap();
    assert_eq!(
        files.create("/images/other/denied", deadline()).err(),
        Some(Error::ReadOnly)
    );
    let file = files.open("/images/other/inner", deadline()).unwrap();
    let mut contents = [0; 23];
    assert_eq!(
        file.read_at(0, &mut contents, deadline()).unwrap(),
        contents.len()
    );
    assert_eq!(&contents, b"stored inside the image");
    drop(file);
    drop(image);
    mounts.unmount(b"/images/other", deadline()).unwrap();
    large_mount_record(&files, &mounts);
    control.unmount(b"/images", deadline()).unwrap();
}

fn large_mount_record(files: &fs::Client<'_>, mounts: &fs::MountControl<'_>) {
    let mut path = b"/images/other".to_vec();
    while path.len() < 4095 {
        let end = (path.len() + 256).min(4095);
        path.push(b'/');
        path.resize(end, b'd');
        files.mkdir_bytes(&path, deadline()).unwrap();
    }
    let source = alloc::vec![b's'; 4096];
    assert_eq!(
        mounts
            .start_mount_tmpfs_at(
                fs::MountTarget {
                    path: &path,
                    source: &source,
                    no_symlink_follow: false
                },
                0,
                false
            )
            .err(),
        Some(Error::InvalidRequest)
    );
    let source = &source[..4095];
    path.extend_from_slice(b"dd");
    assert_eq!(
        mounts
            .start_mount_tmpfs_at(
                fs::MountTarget {
                    path: &path,
                    source,
                    no_symlink_follow: false
                },
                0,
                false
            )
            .err(),
        Some(Error::InvalidRequest)
    );
    path.truncate(4095);
    mounts
        .start_mount_tmpfs_at(
            fs::MountTarget {
                path: &path,
                source,
                no_symlink_follow: false,
            },
            0,
            false,
        )
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let record = (0..)
        .map(|index| {
            files
                .start_volume(index)
                .unwrap()
                .wait(WaitMode::Until(deadline()))
                .unwrap()
        })
        .take_while(Option::is_some)
        .flatten()
        .find(|volume| volume.path == path)
        .unwrap();
    assert_eq!(record.source, source);
    mounts.unmount(&path, deadline()).unwrap();
}

fn memory_volumes(control: &fs::Control<'_>, client: &fs::Client<'_>) {
    control
        .mount_tmpfs(b"/var/cache-memory", 128 * 1024, deadline())
        .unwrap();
    cache_coherence(client, b"/var/cache-memory/file");
    control.unmount(b"/var/cache-memory", deadline()).unwrap();
    client.mkdir("/var/memory", deadline()).unwrap();
    for huge in [false, true] {
        if huge {
            control.mount_hugepages(b"/var/memory", deadline()).unwrap();
        } else {
            control
                .mount_tmpfs(b"/var/memory", 8192, deadline())
                .unwrap();
        }
        let before = client.statfs(b"/var/memory", deadline()).unwrap();
        assert_eq!(
            client.rename("/var/memory/missing", "/var/memory/missing", deadline()),
            Err(Error::NotFound)
        );
        assert_eq!(client.statfs(b"/var/memory", deadline()).unwrap(), before);
        client.mkdir("/var/memory/directory", deadline()).unwrap();
        let file = client.create("/var/memory/file", deadline()).unwrap();
        let directory = client
            .metadata(b"/var/memory/directory", deadline())
            .unwrap();
        let metadata = file.metadata(deadline()).unwrap();
        let before = client.statfs(b"/var/memory", deadline()).unwrap();
        for (source, target, error) in [
            (
                "/var/memory/file",
                "/var/memory/directory",
                Error::IsDirectory,
            ),
            (
                "/var/memory/directory",
                "/var/memory/file",
                Error::NotDirectory,
            ),
        ] {
            assert_eq!(client.rename(source, target, deadline()), Err(error));
            assert_eq!(
                client.metadata(b"/var/memory/file", deadline()).unwrap(),
                metadata
            );
            assert_eq!(
                client
                    .metadata(b"/var/memory/directory", deadline())
                    .unwrap(),
                directory
            );
            assert_eq!(client.statfs(b"/var/memory", deadline()).unwrap(), before);
            assert_eq!(client.read_dir("/var/memory", deadline()).unwrap().len(), 2);
        }
        client
            .rename("/var/memory/file", "/var/memory/file", deadline())
            .unwrap();
        client
            .rename("/var/memory/file", "/var/memory/moved", deadline())
            .unwrap();
        assert_eq!(
            client.metadata(b"/var/memory/file", deadline()),
            Err(Error::NotFound)
        );
        assert_eq!(
            client.metadata(b"/var/memory/moved", deadline()).unwrap(),
            metadata
        );
        drop(file);
        control.unmount(b"/var/memory", deadline()).unwrap();
    }
    client.unlink("/var/memory", deadline()).unwrap();
}

fn service_metadata(client: &fs::Client<'_>) {
    client
        .start_mkdir(b"/var/\xfe")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let directory = client
        .start_open_directory(b"/var/\xfe")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let file = client
        .start_create(b"/var/\xfe/\xff")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let mut initial = file.start_metadata().unwrap();
    assert!(initial.call().is_none());
    let mut attributes = initial.try_complete().unwrap().attributes();
    attributes.permissions = 0o640;
    attributes.uid = 100_000;
    attributes.modified = fs::Timestamp {
        seconds: 4_000_000_000,
        nanoseconds: 987_654_321,
    };
    file.start_set_attributes(attributes)
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        client
            .start_metadata(b"/var/\xfe/\xff")
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .attributes(),
        attributes
    );
    let mut current = file.start_metadata().unwrap();
    assert!(current.call().is_some());
    assert_eq!(
        current
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .attributes(),
        attributes
    );
    assert!(file.start_metadata().unwrap().call().is_none());
    service_links(client, directory, file);
}

fn service_links(client: &fs::Client<'_>, directory: fs::Directory<'_>, file: fs::File<'_>) {
    client
        .start_hard_link(b"/var/\xfe/\xff", b"/var/\xfe/link")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        file.start_metadata()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .links,
        2
    );
    assert_eq!(
        file.start_append(b"first")
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        (0, 5)
    );
    let other = client.open_bytes(b"/var/\xfe/link", deadline()).unwrap();
    let mut linked = other.start_metadata().unwrap();
    assert!(linked.call().is_none());
    assert_eq!(linked.try_complete().unwrap().links, 2);
    assert_eq!(
        other
            .start_append(b"second")
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        (5, 6)
    );
    client
        .start_symlink(b"../\xfe/link", b"/var/\xfe/symlink")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        client
            .start_read_link(b"/var/\xfe/symlink")
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        b"../\xfe/link"
    );
    client
        .start_rename(b"/var/\xfe", b"/var/renamed")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        directory
            .start_read_dir(0)
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        client
            .read_dir_bytes(b"/var/renamed", deadline())
            .unwrap()
            .len(),
        3
    );
    let replaced = client.create("/var/renamed/replaced", deadline()).unwrap();
    client
        .rename("/var/renamed/link", "/var/renamed/replaced", deadline())
        .unwrap();
    let mut metadata = replaced.start_metadata().unwrap();
    assert!(metadata.call().is_none());
    assert_eq!(metadata.try_complete().unwrap().links, 0);
    client
        .rename("/var/renamed/replaced", "/var/renamed/link", deadline())
        .unwrap();
    drop(replaced);
    service_unlink(client, directory, file, other);
}

fn service_unlink(
    client: &fs::Client<'_>,
    directory: fs::Directory<'_>,
    file: fs::File<'_>,
    other: fs::File<'_>,
) {
    client
        .start_unlink(b"/var/renamed/\xff")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    client
        .start_unlink(b"/var/renamed/link")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    client
        .start_unlink(b"/var/renamed/symlink")
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        file.start_metadata()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .links,
        0
    );
    let info = other
        .start_metadata()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!((info.links, info.size), (0, 11));
    let mut bytes = [0; 11];
    file.read_at(0, &mut bytes, deadline()).unwrap();
    assert_eq!(&bytes, b"firstsecond");
    drop(other);
    drop(file);
    client.unlink_bytes(b"/var/renamed", deadline()).unwrap();
    assert!(directory.read_dir(deadline()).unwrap().is_empty());
    drop(directory);
}

fn deadline() -> u64 {
    thread::now_ns().unwrap() + 10_000_000_000
}

fn write_volume(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    directory_operations(&filesystem);
    filesystem.mkdir(b"/work").unwrap();
    filesystem.mkdir(b"/work/child").unwrap();
    let before = filesystem.statistics().unwrap();
    let file = filesystem.create(b"/work/file").unwrap();
    assert_eq!(
        filesystem.statistics().unwrap().free_files + 1,
        before.free_files
    );
    let other = filesystem.open("/work/file").unwrap();
    let bytes = exercise_sparse_writes(&filesystem, &file, &other, before.free_blocks);
    exercise_nospace_and_unlink(&filesystem, file, other, &bytes, before);
    filesystem.unlink(b"/work/child").unwrap();
    filesystem.unlink(b"/work").unwrap();
    let tree = filesystem.open("/data/tree").unwrap();
    tree.write_at(4096 * 4 + 3, b"tree").unwrap();
    let mut text = [0; 4];
    tree.read_exact_at(4096 * 4 + 3, &mut text).unwrap();
    assert_eq!(&text, b"tree");
    drop(tree);
    filesystem.unmount().unwrap();
}

fn exercise_sparse_writes(
    filesystem: &Ext4,
    file: &<Ext4 as FileSystem>::File<'_>,
    other: &<Ext4 as FileSystem>::File<'_>,
    before_free_blocks: u64,
) -> alloc::vec::Vec<u8> {
    let data: alloc::vec::Vec<u8> = (0..9000).map(|index| (index % 239) as u8).collect();
    assert_eq!(file.write_at(4090, &data).unwrap(), data.len());
    assert!(filesystem.statistics().unwrap().free_blocks < before_free_blocks);
    assert_eq!(other.len(), 13090);
    let mut bytes = alloc::vec![1; other.len()];
    other.read_exact_at(0, &mut bytes).unwrap();
    assert!(bytes[..4090].iter().all(|byte| *byte == 0));
    assert_eq!(&bytes[4090..], &data);
    file.truncate(5000).unwrap();
    assert_eq!(other.len(), 5000);
    file.truncate(9000).unwrap();
    bytes.resize(9000, 1);
    other.read_exact_at(0, &mut bytes).unwrap();
    assert!(bytes[5000..].iter().all(|byte| *byte == 0));
    for index in 0..9 {
        file.write_at(index * 8192, &[index as u8 + 1]).unwrap();
    }
    for index in 0..9 {
        let mut byte = [0];
        other.read_exact_at(index * 8192, &mut byte).unwrap();
        assert_eq!(byte, [index as u8 + 1]);
    }
    other.read_exact_at(0, &mut bytes).unwrap();
    bytes
}

fn exercise_nospace_and_unlink(
    filesystem: &Ext4,
    file: <Ext4 as FileSystem>::File<'_>,
    other: <Ext4 as FileSystem>::File<'_>,
    bytes: &[u8],
    before: fs::Statistics,
) {
    let allocated = filesystem.statistics().unwrap();
    let previous_metadata = other.metadata().unwrap();
    assert_eq!(
        file.write_at(0, &alloc::vec![0; SLICE as usize]),
        Err(Error::NoSpace)
    );
    assert_eq!(filesystem.statistics().unwrap(), allocated);
    assert_eq!(other.metadata().unwrap(), previous_metadata);
    let mut restored = alloc::vec![0; bytes.len()];
    other.read_exact_at(0, &mut restored).unwrap();
    assert_eq!(restored, bytes);
    assert!(filesystem.open("/work/file").is_ok());
    filesystem
        .rename(b"/work/file", b"/work/child/moved")
        .unwrap();
    assert!(matches!(
        filesystem.open("/work/file"),
        Err(Error::NotFound)
    ));
    assert_eq!(filesystem.unlink(b"/work/child"), Err(Error::NotEmpty));
    assert_eq!(
        filesystem.rename(b"/work", b"/work/child/cycle"),
        Err(Error::InvalidRequest)
    );
    filesystem.unlink(b"/work/child/moved").unwrap();
    assert!(matches!(
        filesystem.open("/work/child/moved"),
        Err(Error::NotFound)
    ));
    file.write_at(0, b"open after unlink").unwrap();
    let mut head = [0; 17];
    other.read_exact_at(0, &mut head).unwrap();
    assert_eq!(&head, b"open after unlink");
    drop(file);
    drop(other);
    assert_eq!(filesystem.statistics().unwrap(), before);
}

fn metadata_volume(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    let existing = filesystem.open("/data/message").unwrap();
    let birth = existing.metadata().unwrap().birth;
    let attributes = existing.metadata().unwrap().attributes();
    existing.set_attributes(attributes).unwrap();
    existing.fsync().unwrap();
    assert_eq!(existing.metadata().unwrap().birth, birth);
    drop(existing);
    filesystem.mkdir(b"/links").unwrap();
    let file = filesystem.create(b"/links/\xff").unwrap();
    let attributes = fs::Attributes {
        permissions: 0o6751,
        uid: 0x1234_5678,
        gid: 0xabcd_0123,
        accessed: fs::Timestamp {
            seconds: -1,
            nanoseconds: 123_456_789,
        },
        modified: fs::Timestamp {
            seconds: 4_000_000_000,
            nanoseconds: 999_999_999,
        },
        changed: fs::Timestamp {
            seconds: 1_000_000,
            nanoseconds: 42,
        },
    };
    file.set_attributes(attributes).unwrap();
    let before = file.metadata().unwrap();
    assert_eq!(before.attributes(), attributes);
    let mut invalid = attributes;
    invalid.modified.seconds = i64::MAX;
    assert_eq!(file.set_attributes(invalid), Err(Error::Unsupported));
    assert_eq!(file.metadata().unwrap(), before);
    filesystem
        .hard_link(b"/links/\xff", b"/links/alias")
        .unwrap();
    let alias = filesystem.open_bytes(b"/links/alias").unwrap();
    assert_eq!(alias.metadata().unwrap().inode, before.inode);
    assert_eq!(alias.metadata().unwrap().links, 2);
    assert!(before.mount != 0);
    assert_eq!(alias.metadata().unwrap().mount, before.mount);
    assert_eq!(file.append(b"first").unwrap(), (0, 5));
    assert_eq!(alias.append(b"second").unwrap(), (5, 6));
    filesystem.unlink(b"/links/\xff").unwrap();
    assert_eq!(file.metadata().unwrap().links, 1);
    let mut bytes = [0; 11];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"firstsecond");
    filesystem
        .symlink(b"../links/alias", b"/links/short")
        .unwrap();
    let long = alloc::vec![b'x'; 200];
    filesystem.symlink(&long, b"/links/long").unwrap();
    filesystem
        .hard_link(b"/links/short", b"/links/short-alias")
        .unwrap();
    assert_eq!(filesystem.metadata(b"/links/short").unwrap().links, 2);
    assert_eq!(
        filesystem.read_link(b"/links/short").unwrap(),
        b"../links/alias"
    );
    assert_eq!(filesystem.read_link(b"/links/long").unwrap(), long);
    file.fsync().unwrap();
    drop(file);
    drop(alias);
    filesystem.unmount().unwrap();
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    assert_eq!(
        filesystem.metadata(b"/links/alias").unwrap().attributes(),
        attributes
    );
    assert_eq!(
        filesystem.read_link(b"/links/short-alias").unwrap(),
        b"../links/alias"
    );
    assert_eq!(filesystem.read_link(b"/links/long").unwrap(), long);
    directory_session(&filesystem);
    filesystem.unmount().unwrap();
}

fn directory_session(filesystem: &Ext4) {
    filesystem.mkdir(b"/session").unwrap();
    filesystem.create(b"/session/entry").unwrap();
    let directory = filesystem.open_directory(b"/session").unwrap();
    let number = directory.metadata().unwrap().inode;
    filesystem.rename(b"/session", b"/renamed-session").unwrap();
    assert_eq!(directory.metadata().unwrap().inode, number);
    assert_eq!(directory.read_dir().unwrap().len(), 1);
    assert_eq!(filesystem.unmount(), Err(Error::Busy));
    filesystem.unlink(b"/renamed-session/entry").unwrap();
    filesystem.unlink(b"/renamed-session").unwrap();
    assert_eq!(directory.metadata().unwrap().links, 0);
    assert!(directory.read_dir().unwrap().is_empty());
    drop(directory);
}

fn persistence(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    assert!(matches!(
        Ext4::mount(Rc::clone(disk), 0, volume_length(disk)),
        Err(Error::Busy)
    ));
    let file = filesystem.create(b"/persistent").unwrap();
    file.write_at(4093, b"survives reboot").unwrap();
    file.fsync().unwrap();
    assert_eq!(filesystem.unmount(), Err(Error::Busy));
    drop(file);
    filesystem.unmount().unwrap();
    assert_eq!(filesystem.mkdir(b"/closed"), Err(Error::Unavailable));
    assert!(persisted(disk));
}

fn persisted(disk: &Rc<Disk>) -> bool {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    let file = match filesystem.open("/persistent") {
        Ok(file) => file,
        Err(Error::NotFound) => return false,
        Err(error) => panic!("persistent file failed: {error:?}"),
    };
    let mut bytes = [1; 4108];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert!(bytes[..4093].iter().all(|byte| *byte == 0));
    assert_eq!(&bytes[4093..], b"survives reboot");
    drop(file);
    filesystem.unmount().unwrap();
    true
}

fn dirty_volume(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 7 * SLICE, SLICE).unwrap();
    let file = filesystem.create(b"/unmounted").unwrap();
    file.write_at(0, b"dirty").unwrap();
    file.fsync().unwrap();
    drop(file);
    drop(filesystem);
    let recovered = Ext4::mount(Rc::clone(disk), 7 * SLICE, SLICE).unwrap();
    let file = recovered.open("/unmounted").unwrap();
    let mut bytes = [0; 5];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"dirty");
    drop(file);
    recovered.unmount().unwrap();
}

fn read_only(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    assert_eq!(filesystem.statistics().unwrap().flags & 1, 1);
    let file = filesystem.open("/data/message").unwrap();
    assert_ne!(file.metadata().unwrap().mount, 0);
    assert_eq!(file.write_at(0, b"denied"), Err(Error::ReadOnly));
    assert_eq!(filesystem.mkdir(b"/denied"), Err(Error::ReadOnly));
    file.fsync().unwrap();
    drop(file);
    filesystem.unmount().unwrap();
}

fn failure(disk: &Rc<Disk>) {
    let mut superblock = [0; 4096];
    disk.read(0, &mut superblock).unwrap();
    let recovering = superblock[1082..1084] == [0, 0];
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    let file = filesystem.open("/data/message").unwrap();
    if recovering {
        let mut bytes = [0; 7];
        file.read_exact_at(0, &mut bytes).unwrap();
        if disk.capacity() == 5 * SLICE {
            assert_eq!(bytes, [0, 1, 2, 3, 4, 5, 6]);
        } else {
            assert_eq!(&bytes, b"\xc0\x3b\x39\x98log");
            if matches!(disk.capacity() / SLICE, 2 | 6) {
                let mut output = alloc::vec![0; 1024 * 1024 + 4096];
                file.read_exact_at(0, &mut output).unwrap();
                assert!(output[7..].iter().all(|byte| *byte == 0x45));
            }
        }
        file.fsync().unwrap();
        drop(file);
        filesystem.unmount().unwrap();
    } else {
        let mut input =
            alloc::vec![0x45; if disk.capacity() == 2 * SLICE { 1024 * 1024 + 4096 } else { 7 }];
        input[..7].copy_from_slice(b"\xc0\x3b\x39\x98log");
        match file.write_at(0, &input) {
            Ok(count) => assert_eq!(count, input.len()),
            Err(error) => assert_eq!(error, Error::Io),
        }
        assert_eq!(file.fsync(), Err(Error::Io));
        drop(file);
        assert_eq!(filesystem.unmount(), Err(Error::Io));
    }
}

fn recover_orphan(disk: &Rc<Disk>) {
    let start = 8 * SLICE;
    let mut before = [0; 4096];
    disk.read(start, &mut before).unwrap();
    assert_ne!(&before[1256..1260], &[0; 4]);
    let filesystem = Ext4::mount(Rc::clone(disk), start, SLICE).unwrap();
    assert!(matches!(filesystem.open("/orphan"), Err(Error::NotFound)));
    filesystem.unmount().unwrap();
    let mut after = [0; 4096];
    disk.read(start, &mut after).unwrap();
    assert_eq!(&after[1256..1260], &[0; 4]);
    for offset in [1036, 1040] {
        let previous = u32::from_le_bytes(before[offset..offset + 4].try_into().unwrap());
        let current = u32::from_le_bytes(after[offset..offset + 4].try_into().unwrap());
        assert_eq!(current - previous, if offset == 1036 { 3 } else { 1 });
    }
}

fn no_journal(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 9 * SLICE, SLICE).unwrap();
    assert_eq!(filesystem.statistics().unwrap().flags & 1, 1);
    let file = filesystem.open("/data/message").unwrap();
    assert_eq!(file.len(), 12000);
    assert_eq!(file.write_at(0, b"denied"), Err(Error::ReadOnly));
    assert_eq!(filesystem.mkdir(b"/denied"), Err(Error::ReadOnly));
    drop(file);
    filesystem.unmount().unwrap();
}

fn large_write(disk: &Rc<Disk>) {
    let filesystem = Ext4::mount(Rc::clone(disk), 0, volume_length(disk)).unwrap();
    let file = filesystem.create(b"/large").unwrap();
    let size = 4 * 1024 * 1024 + 4096;
    let bytes: alloc::vec::Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
    let first = file.write_at(0, &bytes).unwrap();
    assert!(first > 0);
    assert!(first < bytes.len());
    let mut done = first;
    while done < bytes.len() {
        let count = file.write_at(done, &bytes[done..]).unwrap();
        assert!(count > 0);
        done += count;
    }
    file.fsync().unwrap();
    for offset in [0, bytes.len() / 2, bytes.len() - 4096] {
        let mut output = [0; 4096];
        file.read_exact_at(offset, &mut output).unwrap();
        assert_eq!(output, bytes[offset..offset + output.len()]);
    }
    drop(file);
    filesystem.unlink(b"/large").unwrap();
    filesystem.unmount().unwrap();
}

fn directory_operations(filesystem: &Ext4) {
    filesystem.mkdir(b"/many").unwrap();
    for index in 0..20 {
        let mut path = alloc::vec![b'x'; 240];
        path[..6].copy_from_slice(b"/many/");
        path[6] = b'a' + index;
        drop(filesystem.create(&path).unwrap());
    }
    assert_eq!(filesystem.read_dir(b"/many").unwrap().len(), 20);
    for index in (0..20).step_by(2) {
        let mut target = alloc::vec![b'x'; 240];
        target[..6].copy_from_slice(b"/many/");
        target[6] = b'a' + index;
        let mut source = target.clone();
        source[6] += 1;
        filesystem.unlink(&target).unwrap();
        filesystem.hard_link(&source, &target).unwrap();
        assert_eq!(filesystem.metadata(&target).unwrap().links, 2);
    }
    for index in 0..20 {
        let mut path = alloc::vec![b'x'; 240];
        path[..6].copy_from_slice(b"/many/");
        path[6] = b'a' + index;
        filesystem.unlink(&path).unwrap();
    }
    filesystem.mkdir(b"/many/left").unwrap();
    filesystem.mkdir(b"/many/right").unwrap();
    filesystem.mkdir(b"/many/left/child").unwrap();
    filesystem.mkdir(b"/many/right/empty").unwrap();
    filesystem
        .rename(b"/many/left/child", b"/many/right/moved")
        .unwrap();
    filesystem
        .rename(b"/many/right/moved", b"/many/right/empty")
        .unwrap();
    assert!(filesystem.read_dir(b"/many/left").unwrap().is_empty());
    assert_eq!(filesystem.read_dir(b"/many/right").unwrap().len(), 1);
    filesystem.unlink(b"/many/right/empty").unwrap();
    filesystem.unlink(b"/many/left").unwrap();
    filesystem.unlink(b"/many/right").unwrap();
    let first = filesystem.create(b"/many/first").unwrap();
    first.write_at(0, b"first").unwrap();
    let second = filesystem.create(b"/many/second").unwrap();
    second.write_at(0, b"second").unwrap();
    filesystem.rename(b"/many/first", b"/many/second").unwrap();
    let mut text = [0; 6];
    second.read_exact_at(0, &mut text).unwrap();
    assert_eq!(&text, b"second");
    assert_eq!(filesystem.open("/many/second").unwrap().len(), 5);
    drop(first);
    drop(second);
    filesystem.unlink(b"/many/second").unwrap();
    filesystem.unlink(b"/many").unwrap();
}

fn archive_metadata() {
    let mut bytes = alloc::vec::Vec::new();
    for (name, data, inode, mode, links, major, minor) in [
        (
            b"data/first".as_slice(),
            b"".as_slice(),
            7,
            0o100640,
            2,
            0,
            0,
        ),
        (b"data/second", b"linked", 7, 0o100640, 2, 0, 0),
        (b"data/symlink", b"../data/first", 8, 0o120777, 1, 0, 0),
        (b"data/independent", b"single", 7, 0o100600, 1, 0, 0),
        (b"data/another", b"separate", 7, 0o100600, 1, 0, 0),
        (b"data/major-first", b"", 7, 0o100640, 2, 1, 0),
        (b"data/major-second", b"major", 7, 0o100640, 2, 1, 0),
        (b"data/minor-first", b"minor", 7, 0o100640, 2, 0, 1),
        (b"data/minor-second", b"", 7, 0o100640, 2, 0, 1),
        (b"TRAILER!!!", b"", 0, 0, 0, 0, 0),
    ] {
        bytes.extend_from_slice(b"070701");
        for field in [
            inode,
            mode,
            123,
            456,
            links,
            12345,
            data.len() as u32,
            major,
            minor,
            0,
            0,
            name.len() as u32 + 1,
            0,
        ] {
            bytes.extend_from_slice(alloc::format!("{field:08x}").as_bytes());
        }
        bytes.extend_from_slice(name);
        bytes.push(0);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        bytes.extend_from_slice(data);
        bytes.resize(bytes.len().next_multiple_of(4), 0);
    }
    let mut frames = process::task()
        .allocate(bytes.len().div_ceil(4096) as u64, Rights::READ_WRITE)
        .unwrap();
    frames.write(0, &bytes).unwrap();
    let archive = fs::archive::Archive::new(frames, bytes.len()).unwrap();
    let first = archive.open_bytes(b"data/first").unwrap();
    let second = archive.open_bytes(b"data/second").unwrap();
    assert_eq!(first.metadata(), second.metadata());
    assert_eq!(first.metadata().uid, 123);
    assert_eq!(first.metadata().gid, 456);
    assert_eq!(first.metadata().mode, 0o100640);
    assert_eq!(first.metadata().modified.seconds, 12345);
    assert!(first.metadata().mount != 0);
    assert_eq!(
        first.metadata().mount,
        archive.metadata(b"/").unwrap().mount
    );
    assert_eq!(first.metadata().birth, fs::Timestamp::default());
    let mut output = [0; 6];
    first.read_exact_at(0, &mut output).unwrap();
    assert_eq!(&output, b"linked");
    assert_eq!(
        archive.read_link(b"data/symlink").unwrap(),
        b"../data/first"
    );
    for (name, data) in [
        (b"data/independent".as_slice(), b"single".as_slice()),
        (b"data/another", b"separate"),
        (b"data/major-first", b"major"),
        (b"data/major-second", b"major"),
        (b"data/minor-first", b"minor"),
        (b"data/minor-second", b"minor"),
    ] {
        let file = archive.open_bytes(name).unwrap();
        let mut output = alloc::vec![0; file.len()];
        file.read_exact_at(0, &mut output).unwrap();
        assert_eq!(output, data);
    }
    let directory = archive.open_directory(b"data").unwrap();
    assert_eq!(directory.read_dir().len(), 9);
    assert_eq!(archive.open_directory(b"/").unwrap().read_dir().len(), 1);
    let statistics = archive.statistics().unwrap();
    assert_eq!(statistics.files, 8);
    assert_eq!(statistics.free_files, 0);
    assert_eq!(first.statistics().unwrap(), statistics);
    assert_eq!(directory.statistics().unwrap(), statistics);
}

fn service_reads(file: &fs::File<'_>) {
    let mut first = file.start_read_at(4091, 32).unwrap();
    let mut second = file.start_read_at(0, 13).unwrap();
    let items: alloc::vec::Vec<_> = [first.call(), second.call()]
        .into_iter()
        .flatten()
        .map(|call| runtime::ipc::WaitItem::new(call, runtime::ipc::READABLE))
        .collect();
    if !items.is_empty() {
        runtime::ipc::wait_many(&items, WaitMode::Until(deadline())).unwrap();
    }
    let head = second.wait(WaitMode::Until(deadline())).unwrap();
    assert_eq!(head, (0..13).collect::<alloc::vec::Vec<u8>>());
    let first = first.wait(WaitMode::Until(deadline())).unwrap();
    for (index, byte) in first.iter().enumerate() {
        assert_eq!(*byte, ((4091 + index) % 251) as u8);
    }
}

fn service_writes(client: &fs::Client<'_>) {
    client.mkdir("/var/session", deadline()).unwrap();
    let writable = client.create("/var/session/file", deadline()).unwrap();
    assert_eq!(
        writable
            .start_write_at(5, b"hello")
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        5
    );
    assert_eq!(writable.size(deadline()).unwrap(), 10);
    let mut output = [1; 10];
    assert_eq!(writable.read_at(0, &mut output, deadline()).unwrap(), 10);
    assert_eq!(&output, b"\0\0\0\0\0hello");
    writable
        .start_truncate(7)
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(
        writable
            .start_size()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        7
    );
    assert_eq!(
        client.read_dir("/var/session", deadline()).unwrap().len(),
        1
    );
    client
        .rename("/var/session/file", "/var/session/renamed", deadline())
        .unwrap();
    client.unlink("/var/session/renamed", deadline()).unwrap();
    writable
        .start_fsync()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    drop(writable);
    client.unlink("/var/session", deadline()).unwrap();
    assert!(matches!(
        client
            .start_create(b"/archive-file")
            .unwrap()
            .wait(WaitMode::Until(deadline())),
        Err(Error::ReadOnly)
    ));
}

fn cache_coherence(client: &fs::Client<'_>, path: &[u8]) {
    let file = client.create_bytes(path, deadline()).unwrap();
    let bytes: alloc::vec::Vec<_> = (0..73728).map(|index| (index % 251) as u8).collect();
    assert_eq!(file.write_at(0, &bytes, deadline()).unwrap(), bytes.len());
    let alias = client.open_bytes(path, deadline()).unwrap();
    let mut read = alloc::vec![0; bytes.len()];
    assert_eq!(alias.read_at(0, &mut read, deadline()).unwrap(), read.len());
    assert_eq!(read, bytes);
    let source = file
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let block = source.map_block(12288, false).unwrap();
    file.write_at(12288, b"visible", deadline()).unwrap();
    let after = source.map_block(12288, false).unwrap();
    let mut latest = [0; 7];
    after.read(12288 - after.base, &mut latest).unwrap();
    assert_eq!(&latest, b"visible");
    drop(after);
    drop(block);
    file.write_at(12288, &bytes[12288..12295], deadline())
        .unwrap();
    let mut page = source.map(4096, true).unwrap();
    page.write(7, b"mapped").unwrap();
    let mut text = [0; 6];
    assert_eq!(alias.read_at(4103, &mut text, deadline()).unwrap(), 6);
    assert_eq!(&text, b"mapped");
    file.write_at(4160, b"stored", deadline()).unwrap();
    page.read(64, &mut text).unwrap();
    assert_eq!(&text, b"stored");
    file.fsync(deadline()).unwrap();
    let generation = source.state().unwrap().1;
    file.truncate(4196, deadline()).unwrap();
    assert!(source.state().unwrap().1 > generation);
    page.write(7, b"retain").unwrap();
    alias.read_at(4103, &mut text, deadline()).unwrap();
    assert_eq!(&text, b"retain");
    let discarded = source.map(65536, true);
    assert!(matches!(discarded, Err(Error::InvalidRequest)));
    let mut current = source.map(4096, true).unwrap();
    current.write(200, b"tail").unwrap();
    file.truncate(73728, deadline()).unwrap();
    let mut zeros = alloc::vec![1; 73728 - 4196];
    assert_eq!(
        alias.read_at(4196, &mut zeros, deadline()).unwrap(),
        zeros.len()
    );
    assert!(zeros.iter().all(|byte| *byte == 0));
    drop(current);
    drop(page);
    drop(source);
    drop(alias);
    file.fsync(deadline()).unwrap();
    drop(file);
    client.unlink_bytes(path, deadline()).unwrap();
}

fn cache_writeback(client: &fs::Client<'_>) {
    let before = client.statfs(b"/var", deadline()).unwrap();
    let temporary = client.create("/var/cache-discard", deadline()).unwrap();
    let alias = client.open("/var/cache-discard", deadline()).unwrap();
    temporary.write_at(0, &[0x6a; 1024], deadline()).unwrap();
    assert_eq!(alias.metadata(deadline()).unwrap().blocks, 0);
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks + 1,
        before.free_blocks
    );
    assert_eq!(alias.metadata(deadline()).unwrap().size, 1024);
    client.unlink("/var/cache-discard", deadline()).unwrap();
    drop(temporary);
    let mut retained = [0; 1024];
    alias.read_at(0, &mut retained, deadline()).unwrap();
    assert_eq!(retained, [0x6a; 1024]);
    drop(alias);
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks,
        before.free_blocks
    );
    let archive = client.open_directory(b"/", deadline()).unwrap();
    let directory = client.open_directory(b"/var", deadline()).unwrap();
    for length in [1024_usize, 4096, 10240] {
        let file = client.create("/var/cache-short", deadline()).unwrap();
        file.write_at(0, &alloc::vec![0x63; length], deadline())
            .unwrap();
        assert_eq!(file.size(deadline()).unwrap(), length);
        assert_eq!(file.metadata(deadline()).unwrap().blocks, 0);
        archive
            .start_syncfs()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap();
        assert_eq!(file.metadata(deadline()).unwrap().blocks, 0);
        directory
            .start_syncfs()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap();
        assert_eq!(
            file.metadata(deadline()).unwrap().blocks,
            (length.div_ceil(4096) * 8) as u64
        );
        drop(file);
        client.unlink("/var/cache-short", deadline()).unwrap();
        assert_eq!(
            client.statfs(b"/var", deadline()).unwrap().free_blocks,
            before.free_blocks
        );
    }
    reservation_capacity(client);
    let paths = ["/var/cache-large-a", "/var/cache-large-b"];
    let files = paths.map(|path| client.create(path, deadline()).unwrap());
    let mut bytes = alloc::vec![0; 65536];
    for index in 0..66 {
        bytes.fill(index as u8 + 1);
        let file = &files[index % 2];
        let offset = index / 2 * bytes.len();
        assert_eq!(
            file.write_at(offset, &bytes, deadline()).unwrap(),
            bytes.len()
        );
        assert_eq!(file.write_at(offset + 7, b"cached", deadline()).unwrap(), 6);
    }
    drop(files);
    let files = paths.map(|path| client.open(path, deadline()).unwrap());
    for index in 0..66 {
        let file = &files[index % 2];
        assert_eq!(
            file.read_at(index / 2 * bytes.len(), &mut bytes, deadline())
                .unwrap(),
            bytes.len()
        );
        assert!(
            bytes[..7]
                .iter()
                .chain(bytes[13..].iter())
                .all(|byte| *byte == index as u8 + 1)
        );
        assert_eq!(&bytes[7..13], b"cached");
    }
    // The retained batch spans the journal and needs longer writeback deadlines in debug builds.
    let writeback_deadline = thread::now_ns().unwrap() + 180_000_000_000;
    client.sync(writeback_deadline).unwrap();
    drop(files);
    for path in paths {
        client.unlink(path, deadline()).unwrap();
    }
}

fn reservation_capacity(client: &fs::Client<'_>) {
    let before = client.statfs(b"/var", deadline()).unwrap();
    let reserved = client.create("/var/cache-reserve", deadline()).unwrap();
    let failed = client.create("/var/cache-no-space", deadline()).unwrap();
    let sparse = client
        .create("/var/cache-sparse-space", deadline())
        .unwrap();
    sparse.truncate(65536, deadline()).unwrap();
    let persistent = client.create("/var/cache-sparse-map", deadline()).unwrap();
    persistent.truncate(65536, deadline()).unwrap();
    let fragmented = client.create("/var/cache-fragments", deadline()).unwrap();
    fragmented.truncate(8192, deadline()).unwrap();
    let source = fragmented
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let prefix = source.map(0, false).unwrap();
    fragmented.truncate(4096, deadline()).unwrap();
    fragmented.truncate(65536, deadline()).unwrap();
    let mut position = 0;
    let mut span = 65536;
    loop {
        let mut request = Message::new(WINDOW, &[position, span, 1, 1, 1]).unwrap();
        let response = reserved
            .channel()
            .call(&mut request, Some(deadline()))
            .unwrap();
        if response.tag == 7 {
            if span == 4096 {
                break;
            }
            span = 4096;
            continue;
        }
        assert_eq!(response.tag, 0);
        position += span;
    }
    let exhausted = client.statfs(b"/var", deadline()).unwrap();
    assert_eq!(
        failed.write_at(0, &[1; 8192], deadline()),
        Err(Error::NoSpace)
    );
    assert_eq!(failed.size(deadline()).unwrap(), 0);
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks,
        exhausted.free_blocks
    );
    drop(failed);
    client.unlink("/var/cache-no-space", deadline()).unwrap();
    sparse_capacity(
        client,
        &reserved,
        position as usize,
        &sparse,
        &persistent,
        &fragmented,
    );
    client.unlink("/var/cache-reserve", deadline()).unwrap();
    drop(reserved);
    fragmented.truncate(65536, deadline()).unwrap();
    fragmented.write_at(0, b"shared", deadline()).unwrap();
    let mut bytes = [0; 6];
    prefix.read(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"shared");
    drop(prefix);
    drop(source);
    drop(fragmented);
    drop(persistent);
    drop(sparse);
    client.unlink("/var/cache-fragments", deadline()).unwrap();
    client.unlink("/var/cache-sparse-map", deadline()).unwrap();
    client
        .unlink("/var/cache-sparse-space", deadline())
        .unwrap();
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks,
        before.free_blocks
    );
}

fn sparse_capacity(
    client: &fs::Client<'_>,
    reserved: &fs::File<'_>,
    position: usize,
    sparse: &fs::File<'_>,
    persistent: &fs::File<'_>,
    fragmented: &fs::File<'_>,
) {
    let exhausted = client.statfs(b"/var", deadline()).unwrap();
    for (file, mode) in [(sparse, 1), (persistent, 3), (fragmented, 3)] {
        let mut request = Message::new(WINDOW, &[32768, 1024, mode, 1, 2]).unwrap();
        let response = file.channel().call(&mut request, Some(deadline())).unwrap();
        assert_eq!(response.tag, 7);
        assert_eq!(file.size(deadline()).unwrap(), 65536);
        assert_eq!(file.metadata(deadline()).unwrap().blocks, 0);
        assert_eq!(
            client.statfs(b"/var", deadline()).unwrap().free_blocks,
            exhausted.free_blocks
        );
    }
    // Releasing one promise also retires the retained windows across the full volume.
    let release_deadline = thread::now_ns().unwrap() + 180_000_000_000;
    reserved
        .truncate(position - 4096, release_deadline)
        .unwrap();
    let available = client.statfs(b"/var", deadline()).unwrap().free_blocks;
    assert!(available > exhausted.free_blocks);
    assert!(available - exhausted.free_blocks < 16);
    for (file, mode) in [(sparse, 1), (persistent, 3), (fragmented, 3)] {
        let mut request = Message::new(WINDOW, &[32768, 1024, mode, 1, 2]).unwrap();
        let mut response = file.channel().call(&mut request, Some(deadline())).unwrap();
        assert_eq!(response.tag, 0);
        assert_eq!(response.words()[1], 32768);
        assert_eq!(response.words()[4], 1);
        assert_eq!(file.size(deadline()).unwrap(), 65536);
        assert_eq!(file.metadata(deadline()).unwrap().blocks, 0);
        assert_eq!(
            client.statfs(b"/var", deadline()).unwrap().free_blocks + 1,
            available
        );
        let mut frames = response
            .take_handle(0)
            .unwrap()
            .downcast::<runtime::Memory>()
            .unwrap();
        frames
            .write(response.words()[5] as usize * 4096, b"granted")
            .unwrap();
        let mut bytes = [0; 7];
        file.read_at(32768, &mut bytes, deadline()).unwrap();
        assert_eq!(&bytes, b"granted");
        file.fsync(deadline()).unwrap();
        assert_eq!(file.metadata(deadline()).unwrap().blocks, 8);
        drop(frames);
        drop(response);
        file.truncate(4096, deadline()).unwrap();
        file.truncate(65536, deadline()).unwrap();
        assert_eq!(
            client.statfs(b"/var", deadline()).unwrap().free_blocks,
            available
        );
    }
}

fn mapped_capacity(control: &fs::Control<'_>, client: &fs::Client<'_>) {
    use runtime::memory::{MappedPages, Permissions};
    control
        .mount_tmpfs(b"/var/cache-quota", 8192, deadline())
        .unwrap();
    let file = client.create("/var/cache-quota/file", deadline()).unwrap();
    assert_eq!(file.write_at(0, &[0x5a; 8192], deadline()).unwrap(), 8192);
    let source = file
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let page = source.map(0, true).unwrap();
    let mapped = MappedPages::map(&page.frames, page.first, 1, Permissions::ReadWrite).unwrap();
    drop(page);
    file.truncate(0, deadline()).unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    assert_eq!(
        file.write_at(0, &[0; 8192], deadline()),
        Err(Error::NoSpace)
    );
    assert_eq!(file.size(deadline()).unwrap(), 0);
    drop(mapped);
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        2
    );
    assert_eq!(file.write_at(0, &[0x79; 8192], deadline()).unwrap(), 8192);
    let retained = source.map(0, false).unwrap();
    drop(source);
    drop(file);
    client.unlink("/var/cache-quota/file", deadline()).unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    drop(retained);
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        2
    );
    contiguous_capacity(client);
    session_authority(control, client);
    writable_capacity(control, client);
    control.unmount(b"/var/cache-quota", deadline()).unwrap();
}

fn session_authority(control: &fs::Control<'_>, client: &fs::Client<'_>) {
    use runtime::memory::{MappedPages, Permissions};
    let file = client
        .create("/var/cache-quota/authority", deadline())
        .unwrap();
    file.write_at(0, &[0x31; 1024], deadline()).unwrap();
    let other = control.connect(deadline()).unwrap();
    let mut identity = Message::new(13, &[]).unwrap();
    assert_eq!(
        file.channel()
            .call(&mut identity, Some(deadline()))
            .unwrap()
            .tag,
        0
    );
    assert_eq!(
        other
            .channel()
            .call(&mut identity, Some(deadline()))
            .unwrap()
            .tag,
        1
    );
    let alias = other
        .open("/var/cache-quota/authority", deadline())
        .unwrap();
    file.write_at(1024, &[0x62; 1024], deadline()).unwrap();
    assert_eq!(alias.metadata(deadline()).unwrap().size, 2048);
    let readonly = client
        .start_open_at(
            None,
            b"/var/cache-quota/authority",
            fs::OpenOptions {
                path_only: false,
                write: false,
                create: false,
                exclusive: false,
                truncate: false,
                permissions: 0,
            },
            true,
            false,
        )
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let fs::client::OpenedNode::File(readonly) = readonly else {
        panic!("regular file");
    };
    assert_eq!(
        readonly.write_at(2048, b"denied", deadline()),
        Err(Error::ReadOnly)
    );
    assert_eq!(readonly.truncate(4096, deadline()), Err(Error::ReadOnly));
    assert_eq!(file.size(deadline()).unwrap(), 2048);
    let exported = fs::File::from_channel(
        process::task(),
        readonly.into_channel().unwrap(),
        deadline(),
    )
    .unwrap();
    assert_eq!(
        exported.write_at(0, b"denied", deadline()),
        Err(Error::ReadOnly)
    );
    let mut namespace = Message::new(1, &[1, u64::from(b'/')]).unwrap();
    assert_eq!(
        exported
            .channel()
            .call(&mut namespace, Some(deadline()))
            .unwrap()
            .tag,
        1
    );
    let source = file
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let page = source.map(0, false).unwrap();
    let executable =
        MappedPages::map(&page.frames, page.first, 1, Permissions::ReadExecute).unwrap();
    file.write_at(0, b"executable", deadline()).unwrap();
    let mut bytes = [0; 10];
    executable.read(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"executable");
    file.truncate(1500, deadline()).unwrap();
    assert_eq!(alias.metadata(deadline()).unwrap().size, 1500);
    drop(executable);
    drop(page);
    drop(source);
    drop(exported);
    drop(alias);
    drop(other);
    drop(file);
    client
        .unlink("/var/cache-quota/authority", deadline())
        .unwrap();
    let pending = client.start_create(b"/var/cache-quota/abandoned").unwrap();
    let _ = pending.cancel();
    drop(pending);
    let pending = client.start_open(b"/var/cache-quota/window").unwrap();
    drop(pending);
    if client
        .metadata(b"/var/cache-quota/abandoned", deadline())
        .is_ok()
    {
        client
            .unlink("/var/cache-quota/abandoned", deadline())
            .unwrap();
    }
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        2
    );
}

fn contiguous_capacity(client: &fs::Client<'_>) {
    let file = client
        .create("/var/cache-quota/window", deadline())
        .unwrap();
    file.write_at(0, &[0x5a; 8192], deadline()).unwrap();
    let mut request = Message::new(WINDOW, &[0, 8192, 0, 0, 0]).unwrap();
    let window = file.channel().call(&mut request, Some(deadline())).unwrap();
    assert_eq!(window.handles().len(), 3);
    let source = file
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let page = source.map(4096, false).unwrap();
    drop(source);
    file.truncate(0, deadline()).unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    assert_eq!(file.write_at(0, b"x", deadline()), Err(Error::NoSpace));
    assert_eq!(file.size(deadline()).unwrap(), 0);
    drop(window);
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    drop(page);
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        2
    );
    file.write_at(0, &[0x79; 8192], deadline()).unwrap();
    drop(file);
    client
        .unlink("/var/cache-quota/window", deadline())
        .unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-quota", deadline())
            .unwrap()
            .free_blocks,
        2
    );
}

fn writable_capacity(control: &fs::Control<'_>, client: &fs::Client<'_>) {
    control
        .mount_tmpfs(b"/var/cache-grants", 20 * 4096, deadline())
        .unwrap();
    let before = client.statfs(b"/var/cache-grants", deadline()).unwrap();
    let file = client.create("/var/cache-grants/file", deadline()).unwrap();
    let alias = client.open("/var/cache-grants/file", deadline()).unwrap();
    for index in 0..64 {
        file.write_at(index * 1024, &[index as u8; 1024], deadline())
            .unwrap();
    }
    assert_eq!(alias.size(deadline()).unwrap(), 65536);
    assert_eq!(
        client
            .statfs(b"/var/cache-grants", deadline())
            .unwrap()
            .free_blocks
            + 16,
        before.free_blocks
    );
    let other = client
        .create("/var/cache-grants/other", deadline())
        .unwrap();
    other.write_at(0, &[0x7a; 3 * 4096], deadline()).unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-grants", deadline())
            .unwrap()
            .free_blocks,
        1
    );
    assert_eq!(
        file.write_at(65536, &[0x6a; 1024], deadline()).unwrap(),
        1024
    );
    assert_eq!(alias.size(deadline()).unwrap(), 65536 + 1024);
    let mut bytes = [0; 1024];
    alias.read_at(65536, &mut bytes, deadline()).unwrap();
    assert_eq!(bytes, [0x6a; 1024]);
    assert_eq!(
        client
            .statfs(b"/var/cache-grants", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    assert_eq!(file.write_at(69632, b"x", deadline()), Err(Error::NoSpace));
    assert_eq!(alias.size(deadline()).unwrap(), 65536 + 1024);
    assert_eq!(
        client
            .statfs(b"/var/cache-grants", deadline())
            .unwrap()
            .free_blocks,
        0
    );
    drop(alias);
    drop(file);
    drop(other);
    client.unlink("/var/cache-grants/file", deadline()).unwrap();
    client
        .unlink("/var/cache-grants/other", deadline())
        .unwrap();
    assert_eq!(
        client
            .statfs(b"/var/cache-grants", deadline())
            .unwrap()
            .free_blocks,
        before.free_blocks
    );
    control.unmount(b"/var/cache-grants", deadline()).unwrap();
}

fn shared_windows(client: &fs::Client<'_>) {
    let file = client.create("/var/window-file", deadline()).unwrap();
    let bytes: alloc::vec::Vec<_> = (0..512 * 1024).map(|index| (index % 251) as u8).collect();
    assert_eq!(file.write_at(0, &bytes, deadline()).unwrap(), bytes.len());
    file.fsync(deadline()).unwrap();
    let before = client.statfs(b"/var", deadline()).unwrap().free_blocks;
    window_grants(&file);
    file.fsync(deadline()).unwrap();
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks,
        before
    );
    shared_window_io(client, &file, &bytes);
    shared_window_reservation(client, &file);
    drop(file);
    client.unlink("/var/window-file", deadline()).unwrap();
}

fn shared_window_io(client: &fs::Client<'_>, file: &fs::File<'_>, bytes: &[u8]) {
    let mut read = file.start_read_at(0, bytes.len()).unwrap();
    assert_eq!(read.wait(WaitMode::Until(deadline())).unwrap(), bytes);
    assert_eq!(
        read.try_complete(),
        Err(Error::Runtime(runtime::Error::Kernel(
            runtime::KernelError::InvalidState
        )))
    );
    let mut output = [0; 16];
    assert_eq!(
        file.read_at(0, &mut output, deadline()).unwrap(),
        output.len()
    );
    let mut ready = file.start_read_at(0, output.len()).unwrap();
    assert!(ready.call().is_none());
    assert_eq!(ready.try_complete().unwrap(), output);
    let mut pending = file.start_write_at(0, b"shared").unwrap();
    assert_eq!(pending.wait(WaitMode::Until(deadline())).unwrap(), 6);
    let mut ready = file.start_write_at(0, b"stored").unwrap();
    assert!(ready.call().is_none());
    assert_eq!(ready.try_complete().unwrap(), 6);
    assert_eq!(
        ready.try_complete(),
        Err(Error::Runtime(runtime::Error::Kernel(
            runtime::KernelError::InvalidState
        )))
    );
    let alias = client.open("/var/window-file", deadline()).unwrap();
    let mut cold = alias.start_read_at(0, 16).unwrap();
    drop(alias);
    assert_eq!(
        &cold.wait(WaitMode::Until(deadline())).unwrap()[..6],
        b"stored"
    );
    file.truncate(4096, deadline()).unwrap();
    assert!(
        file.start_read_at(8192, 1)
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .is_empty()
    );
    file.truncate(12288, deadline()).unwrap();
    assert_eq!(
        file.start_read_at(8192, 4096)
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        alloc::vec![0; 4096]
    );
    file.truncate(0, deadline()).unwrap();
}

fn shared_window_reservation(client: &fs::Client<'_>, file: &fs::File<'_>) {
    let alias = client.open("/var/window-file", deadline()).unwrap();
    let mut reserve = Message::new(WINDOW, &[0, 1024, 1, 0, 0]).unwrap();
    let reservation = file.channel().call(&mut reserve, Some(deadline())).unwrap();
    assert_eq!(reservation.words()[4], 1);
    assert_eq!(alias.size(deadline()).unwrap(), 0);
    assert_eq!(alias.metadata(deadline()).unwrap().size, 0);
    drop(reservation);
    let mut first = file.start_write_at(0, &[0x61; 1024]).unwrap();
    first.wait(WaitMode::Until(deadline())).unwrap();
    assert_eq!(alias.size(deadline()).unwrap(), 1024);
    assert_eq!(
        client
            .metadata(b"/var/window-file", deadline())
            .unwrap()
            .size,
        1024
    );
    let mut local = file.start_write_at(1024, &[0x62; 1024]).unwrap();
    assert!(local.call().is_none());
    assert_eq!(local.try_complete().unwrap(), 1024);
    let mut metadata = alias.start_metadata().unwrap();
    assert!(metadata.call().is_none());
    assert_eq!(metadata.try_complete().unwrap().size, 2048);
    assert_eq!(alias.append(b"tail", deadline()).unwrap(), (2048, 4));
    let mut observed = [0; 5];
    alias.read_at(2047, &mut observed, deadline()).unwrap();
    assert_eq!(&observed, b"btail");
    file.truncate(1025, deadline()).unwrap();
    assert_eq!(
        alias
            .start_metadata()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .size,
        1025
    );
    file.write_at(4096, b"end", deadline()).unwrap();
    let mut hole = [1; 3071];
    assert_eq!(
        alias.read_at(1025, &mut hole, deadline()).unwrap(),
        hole.len()
    );
    assert_eq!(hole, [0; 3071]);
    let mut attributes = file.metadata(deadline()).unwrap().attributes();
    attributes.permissions = 0o444;
    alias.set_attributes(attributes, deadline()).unwrap();
    assert_eq!(
        file.start_metadata()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .attributes(),
        attributes
    );
    assert_eq!(alias.size(deadline()).unwrap(), 4099);
    attributes.permissions = 0o644;
    alias.set_attributes(attributes, deadline()).unwrap();
    file.fsync(deadline()).unwrap();
    drop(alias);
    drop(local);
    drop(first);
}

fn window_grants(file: &fs::File<'_>) {
    let mut held = alloc::vec::Vec::new();
    for (mode, offset) in [0, 1]
        .into_iter()
        .flat_map(|mode| [0, 4096, 65536 - 4096, 65536].map(|offset| (mode, offset)))
    {
        let have_status = u64::from(!held.is_empty());
        let have_completion = if mode == 1 { 2 } else { have_status };
        let mut request =
            Message::new(WINDOW, &[offset, 1024, mode, have_status, have_completion]).unwrap();
        let mut response = file.channel().call(&mut request, Some(deadline())).unwrap();
        let base = offset / 65536 * 65536;
        assert_eq!(response.tag, 0);
        assert_eq!(response.words()[1], base);
        assert_eq!(response.words()[3..6], [WINDOW_CONTIGUOUS, 16, 0]);
        assert_eq!(response.words()[6] & 0xff, 1 - have_status);
        assert_eq!(response.words()[7] & 0xff, 1 - have_status);
        assert_eq!(
            response.handles().len(),
            if have_status == 0 { 3 } else { 1 }
        );
        let frames = response
            .take_handle(0)
            .unwrap()
            .downcast::<runtime::Memory>()
            .unwrap();
        let mut bytes = [0; 4096];
        frames.read((offset - base) as usize, &mut bytes).unwrap();
        for (index, byte) in bytes.iter().enumerate() {
            assert_eq!(*byte, ((offset as usize + index) % 251) as u8);
        }
        while let Some(handle) = response.take_handle(0) {
            held.push(handle);
        }
    }
}

fn sparse_windows(client: &fs::Client<'_>) {
    let file = client.create("/var/window-sparse", deadline()).unwrap();
    file.truncate(65536, deadline()).unwrap();
    let before = file.metadata(deadline()).unwrap().blocks;
    let mut zeros = [1; 4096];
    assert_eq!(
        file.read_at(32768, &mut zeros, deadline()).unwrap(),
        zeros.len()
    );
    assert_eq!(zeros, [0; 4096]);
    let source = file
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let mut page = source.map(0, true).unwrap();
    page.write(0, b"mapped").unwrap();
    file.fsync(deadline()).unwrap();
    assert_eq!(file.metadata(deadline()).unwrap().blocks, before + 128);
    file.write_at(8192, b"stored", deadline()).unwrap();
    file.fsync(deadline()).unwrap();
    assert_eq!(file.metadata(deadline()).unwrap().blocks, before + 128);
    assert_eq!(
        file.read_at(32768, &mut zeros, deadline()).unwrap(),
        zeros.len()
    );
    assert_eq!(zeros, [0; 4096]);
    drop(page);
    drop(source);
    drop(file);
    client.unlink("/var/window-sparse", deadline()).unwrap();
}
