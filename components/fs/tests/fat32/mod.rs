// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::rc::Rc;
use devmgr::{
    block::{self, Block, Session},
    device::DeviceDescription,
};
use fs::{Error, ReadAt, block::Disk, fat32::Fat32};
use runtime::{
    DeviceSet, ObjectType, Rights,
    ipc::{Message, WaitMode},
    process, thread,
};

const SIZE: u64 = 64 * 1024 * 1024;

fn main() {
    let bootstrap = process::bootstrap().unwrap();
    let devices = bootstrap
        .receive(WaitMode::Poll)
        .unwrap()
        .take_handle(0)
        .unwrap()
        .downcast::<DeviceSet>()
        .unwrap();
    let mut cursor = 0;
    let mut tested = 0;
    while let Some(id) = devices.next(cursor).unwrap() {
        cursor = id;
        let description = DeviceDescription::new(&devices, id).unwrap();
        let Some(configuration) = block::probe(&description).unwrap() else {
            continue;
        };
        let grant = devices
            .claim_group(
                description.info().group.unwrap(),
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
        let service = !disk.read_only() && disk.capacity() > 2 * SIZE;
        drop(disk);
        if service {
            mount_service(&control, id);
        }
        drop(control);
        worker.join().unwrap();
        tested += 1;
    }
    assert_eq!(tested, 4);
    bootstrap
        .send(&mut Message::new(73, &[2]).unwrap(), WaitMode::Forever)
        .unwrap();
}

fn exercise(disk: &Rc<Disk>) {
    if !disk.read_only() && disk.capacity() <= 2 * SIZE {
        failure(disk);
        return;
    }
    let filesystem = Fat32::mount(Rc::clone(disk), 0, SIZE).unwrap();
    assert!(matches!(
        Fat32::mount(Rc::clone(disk), 0, SIZE),
        Err(Error::Busy)
    ));
    verify_initial_read(&filesystem);
    if !disk.read_only() {
        verify_cold_hole(&filesystem);
    }
    let stats = filesystem.statistics().unwrap();
    assert_eq!(stats.kind, 0x4d44);
    assert!(stats.free_blocks > 0 && stats.free_blocks < stats.blocks);
    if disk.read_only() {
        assert_eq!(filesystem.create(b"/denied").err(), Some(Error::ReadOnly));
        assert_eq!(
            filesystem
                .open_bytes(b"/data/Short.bin")
                .unwrap()
                .write_at(0, b"x"),
            Err(Error::ReadOnly)
        );
    } else {
        write_volume(&filesystem);
    }
    filesystem.unmount().unwrap();
    let remounted = Fat32::mount(Rc::clone(disk), 0, SIZE).unwrap();
    drop(filesystem);
    let filesystem = remounted;
    verify_remount(disk, &filesystem);
    filesystem.unmount().unwrap();
    drop(filesystem);
    if !disk.read_only() {
        no_space(disk);
        active_fat(disk, stats.free_blocks);
        wide_sectors(disk);
    }
}

fn verify_initial_read(filesystem: &Fat32) {
    assert_eq!(
        filesystem.open_bytes(b"/data").err(),
        Some(Error::IsDirectory)
    );
    assert_eq!(
        filesystem.open_bytes(b"/missing").err(),
        Some(Error::NotFound)
    );
    for name in [
        b"/data/short.BIN".as_slice(),
        "/DATA/Long filename café.txt".as_bytes(),
        b"/data/LONGFI~1.TXT".as_slice(),
    ] {
        let file = filesystem.open_bytes(name).unwrap();
        assert_eq!(file.len(), 12000);
        assert_eq!(filesystem.unmount(), Err(Error::Busy));
        let mut bytes = [0; 12000];
        file.read_exact_at(0, &mut bytes).unwrap();
        assert!(
            bytes
                .iter()
                .enumerate()
                .all(|(index, byte)| *byte == (index % 251) as u8)
        );
        let mut edge = [0; 33];
        assert_eq!(file.read_at(11983, &mut edge).unwrap(), 17);
        assert_eq!(file.read_at(usize::MAX, &mut edge).unwrap(), 0);
        assert_eq!(
            filesystem.metadata(name).unwrap().inode,
            file.metadata().unwrap().inode
        );
    }
    let entries = filesystem.read_dir(b"/data").unwrap();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| entry.name == "Long filename café.txt".as_bytes())
    );
}

fn verify_cold_hole(filesystem: &Fat32) {
    let cold = filesystem.create(b"/initial-capacity").unwrap();
    let bytes = alloc::vec![0x72; 65536 + 4096];
    assert_eq!(cold.write_at(0, &bytes).unwrap(), bytes.len());
    cold.truncate(512).unwrap();
    cold.write_at(65536, b"tail").unwrap();
    let mut hole = alloc::vec![1; 65536 - 512];
    cold.read_exact_at(512, &mut hole).unwrap();
    assert!(hole.iter().all(|byte| *byte == 0));
    drop(cold);
    filesystem.unlink(b"/initial-capacity").unwrap();
}

fn verify_remount(disk: &Rc<Disk>, filesystem: &Fat32) {
    assert!(matches!(
        Fat32::mount(Rc::clone(disk), 0, SIZE),
        Err(Error::Busy)
    ));
    if !disk.read_only() {
        for offset in [SIZE, 2 * SIZE] {
            assert!(matches!(
                Fat32::mount(Rc::clone(disk), offset, SIZE),
                Err(Error::InvalidData)
            ));
        }
    }
    if disk.read_only() {
        assert_eq!(filesystem.read_dir(b"/").unwrap().len(), 1);
    } else {
        let file = filesystem.open_bytes(b"/persist.bin").unwrap();
        let mut data = [0; 12000];
        file.read_exact_at(0, &mut data).unwrap();
        assert!(
            data.iter()
                .enumerate()
                .all(|(index, byte)| *byte == (index % 251) as u8)
        );
    }
}

fn write_volume(filesystem: &Fat32) {
    let free = filesystem.statistics().unwrap().free_blocks;
    write_work_directory(filesystem, free);
    write_directory_renames(filesystem);
    write_many_entries_and_persist(filesystem, free);
}

fn write_work_directory(filesystem: &Fat32, free: u64) {
    filesystem.mkdir(b"/work").unwrap();
    let first = filesystem.create("/work/straße".as_bytes()).unwrap();
    let second = filesystem.create(b"/work/strasse").unwrap();
    first.write_at(0, b"first").unwrap();
    second.write_at(0, b"second").unwrap();
    assert_eq!(
        filesystem
            .open_bytes("/WORK/STRAßE".as_bytes())
            .unwrap()
            .metadata()
            .unwrap()
            .inode,
        first.metadata().unwrap().inode
    );
    assert_eq!(
        filesystem
            .open_bytes(b"/WORK/STRASSE")
            .unwrap()
            .metadata()
            .unwrap()
            .inode,
        second.metadata().unwrap().inode
    );
    assert_ne!(
        first.metadata().unwrap().inode,
        second.metadata().unwrap().inode
    );
    drop(first);
    drop(second);
    filesystem.unlink("/work/straße".as_bytes()).unwrap();
    filesystem.unlink(b"/work/strasse").unwrap();
    let file = filesystem.create("/work/source α.txt".as_bytes()).unwrap();
    assert_eq!(
        filesystem.create("/WORK/SOURCE α.TXT".as_bytes()).err(),
        Some(Error::AlreadyExists)
    );
    assert_eq!(
        filesystem.create(b"/work/bad:name").err(),
        Some(Error::InvalidRequest)
    );
    assert_eq!(filesystem.unlink(b"/work"), Err(Error::NotEmpty));
    let pattern = [0x6d; 8193];
    file.write_at(513, &pattern).unwrap();
    let mut bytes = [0xff; 8706];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert!(bytes[..513].iter().all(|byte| *byte == 0));
    assert_eq!(&bytes[513..], &pattern);
    file.write_at(510, b"across").unwrap();
    assert_eq!(file.append(b"end").unwrap(), (8706, 3));
    file.truncate(1).unwrap();
    file.truncate(1025).unwrap();
    let mut bytes = [0xff; 1025];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert!(bytes.iter().all(|byte| *byte == 0));
    let inode = file.metadata().unwrap().inode;
    filesystem
        .rename("/work/source α.txt".as_bytes(), b"/work/dest")
        .unwrap();
    let other = filesystem.open_bytes(b"/work/dest").unwrap();
    assert_eq!(other.metadata().unwrap().inode, inode);
    other.append(b"shared").unwrap();
    assert_eq!(file.len(), 1031);
    filesystem.unlink(b"/work/dest").unwrap();
    assert_eq!(
        filesystem.open_bytes(b"/work/dest").err(),
        Some(Error::NotFound)
    );
    assert_eq!(file.metadata().unwrap().links, 0);
    file.write_at(4097, b"open").unwrap();
    assert_eq!(other.len(), 4101);
    drop(other);
    drop(file);
    filesystem.unlink(b"/work").unwrap();
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free);
}

fn write_directory_renames(filesystem: &Fat32) {
    filesystem.mkdir(b"/a").unwrap();
    filesystem.mkdir(b"/a/b").unwrap();
    let child = filesystem.open_directory(b"/a/b").unwrap();
    filesystem.rename(b"/a", b"/moved").unwrap();
    assert_eq!(child.path().unwrap(), b"moved/b");
    assert_eq!(
        child.parent_metadata().unwrap().unwrap().inode,
        filesystem.metadata(b"/moved").unwrap().inode
    );
    assert_eq!(
        filesystem.rename(b"/moved", b"/moved/b/c"),
        Err(Error::InvalidRequest)
    );
    filesystem.mkdir(b"/other").unwrap();
    filesystem.rename(b"/moved/b", b"/other/child").unwrap();
    assert_eq!(child.path().unwrap(), b"other/child");
    filesystem.unlink(b"/other/child").unwrap();
    assert_eq!(child.path(), Err(Error::NotFound));
    drop(child);
    filesystem.unlink(b"/other").unwrap();
    filesystem.unlink(b"/moved").unwrap();

    let target = filesystem.create(b"/target").unwrap();
    target.write_at(0, b"old").unwrap();
    let source = filesystem.create(b"/source").unwrap();
    source.write_at(0, b"new").unwrap();
    filesystem.rename(b"/source", b"/target").unwrap();
    assert_eq!(target.metadata().unwrap().links, 0);
    let mut old = [0; 3];
    target.read_exact_at(0, &mut old).unwrap();
    assert_eq!(&old, b"old");
    drop(target);
    filesystem.rename(b"/target", b"/TARGET").unwrap();
    assert_eq!(
        source.metadata().unwrap().inode,
        filesystem.metadata(b"/TARGET").unwrap().inode
    );
    filesystem.unlink(b"/TARGET").unwrap();
    drop(source);
}

fn write_many_entries_and_persist(filesystem: &Fat32, free: u64) {
    filesystem.mkdir(b"/many").unwrap();
    for index in 0..20 {
        drop(
            filesystem
                .create(alloc::format!("/many/Long entry {index}.txt").as_bytes())
                .unwrap(),
        );
    }
    assert_eq!(filesystem.read_dir(b"/many").unwrap().len(), 20);
    for index in 0..20 {
        filesystem
            .unlink(alloc::format!("/many/Long entry {index}.txt").as_bytes())
            .unwrap();
    }
    let name = alloc::format!("/many/{}", "x".repeat(255));
    drop(filesystem.create(name.as_bytes()).unwrap());
    assert_eq!(filesystem.read_dir(b"/many").unwrap()[0].name.len(), 255);
    filesystem.unlink(name.as_bytes()).unwrap();
    filesystem.unlink(b"/many").unwrap();
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free);

    let file = filesystem.create(b"/persist.bin").unwrap();
    let mut data = [0; 12000];
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = (index % 251) as u8;
    }
    file.write_at(0, &data).unwrap();
    let mut attributes = file.metadata().unwrap().attributes();
    attributes.modified = fs::Timestamp {
        seconds: 946684800,
        nanoseconds: 0,
    };
    attributes.changed = attributes.modified;
    attributes.permissions = 0o444;
    file.set_attributes(attributes).unwrap();
    assert_eq!(file.write_at(0, b"x"), Err(Error::ReadOnly));
    assert_eq!(filesystem.unlink(b"/persist.bin"), Err(Error::ReadOnly));
    assert_eq!(file.metadata().unwrap().modified, attributes.modified);
    attributes.permissions = 0o644;
    file.set_attributes(attributes).unwrap();
    file.fsync().unwrap();
}

fn no_space(disk: &Rc<Disk>) {
    let filesystem = Fat32::mount(Rc::clone(disk), 3 * SIZE, SIZE).unwrap();
    let free = 4;
    let file = filesystem.create(b"/small").unwrap();
    assert_eq!(file.write_at(0, &[0; 4096]), Err(Error::NoSpace));
    assert_eq!(file.len(), 0);
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free);
    file.write_at(0, b"ok").unwrap();
    assert_eq!(file.len(), 2);
    drop(file);
    filesystem.unlink(b"/small").unwrap();
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free);
    filesystem.unmount().unwrap();
}

fn active_fat(disk: &Rc<Disk>, free: u64) {
    let filesystem = Fat32::mount(Rc::clone(disk), 4 * SIZE, SIZE).unwrap();
    let file = filesystem.create(b"/active.bin").unwrap();
    file.write_at(0, b"active FAT").unwrap();
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free - 1);
    file.truncate(0).unwrap();
    assert_eq!(filesystem.statistics().unwrap().free_blocks, free);
    file.write_at(0, b"active FAT").unwrap();
    drop(file);
    filesystem.unmount().unwrap();
    drop(filesystem);
    let filesystem = Fat32::mount(Rc::clone(disk), 4 * SIZE, SIZE).unwrap();
    let file = filesystem.open_bytes(b"/active.bin").unwrap();
    let mut bytes = [0; 10];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert_eq!(&bytes, b"active FAT");
    drop(file);
    filesystem.unmount().unwrap();
}

fn wide_sectors(disk: &Rc<Disk>) {
    let filesystem = Fat32::mount(Rc::clone(disk), 5 * SIZE, 8 * SIZE).unwrap();
    let file = filesystem.open_bytes(b"/wide.bin").unwrap();
    let mut bytes = [0; 12000];
    file.read_exact_at(0, &mut bytes).unwrap();
    assert!(
        bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == (index % 251) as u8)
    );
    drop(file);
    let file = filesystem.create(b"/wide-write.bin").unwrap();
    file.write_at(0, b"wide sectors").unwrap();
    file.fsync().unwrap();
    drop(file);
    filesystem.unmount().unwrap();
}

fn failure(disk: &Rc<Disk>) {
    let filesystem = Fat32::mount(Rc::clone(disk), 0, SIZE).unwrap();
    let free = filesystem.statistics().unwrap().free_blocks;
    if disk.capacity() == SIZE {
        let file = filesystem.create(b"/failed").unwrap();
        assert_eq!(file.fsync(), Err(Error::Io));
        drop(file);
    } else {
        let file = filesystem.create(b"/flush").unwrap();
        file.write_at(0, b"before flush").unwrap();
        assert_eq!(file.fsync(), Err(Error::Io));
        assert_eq!(file.write_at(0, b"after flush"), Err(Error::Unavailable));
    }
    assert_eq!(filesystem.create(b"/after").err(), Some(Error::Unavailable));
    drop(filesystem);
    let filesystem = Fat32::mount(Rc::clone(disk), 0, SIZE).unwrap();
    if disk.capacity() == SIZE {
        assert_eq!(
            filesystem.open_bytes(b"/failed").err(),
            Some(Error::NotFound)
        );
        assert_eq!(filesystem.statistics().unwrap().free_blocks, free);
    } else {
        assert_eq!(filesystem.open_bytes(b"/flush").unwrap().len(), 12);
    }
    filesystem.unmount().unwrap();
}

fn deadline() -> u64 {
    thread::now_ns().unwrap() + 30_000_000_000
}

fn mount_service(device: &runtime::Handle<runtime::Channel>, id: u32) {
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
    let client = control.connect(deadline()).unwrap();
    control
        .mount(
            b"/var",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SIZE,
            deadline(),
        )
        .unwrap();
    let temporary = client
        .create("/var/temporary-reserved", deadline())
        .unwrap();
    temporary.write_at(0, b"delayed", deadline()).unwrap();
    let reserved = client.statfs(b"/var", deadline()).unwrap();
    assert_eq!(reserved.kind, 0x4d44);
    client
        .unlink("/var/temporary-reserved", deadline())
        .unwrap();
    drop(temporary);
    assert_eq!(
        client.statfs(b"/var", deadline()).unwrap().free_blocks,
        reserved.free_blocks + 4096u64.div_ceil(reserved.block_size)
    );
    let file = client.open("/var/persist.bin", deadline()).unwrap();
    let mut bytes = [0; 33];
    assert_eq!(file.read_at(11983, &mut bytes, deadline()).unwrap(), 17);
    assert!(
        bytes[..17]
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == ((11983 + index) % 251) as u8)
    );
    assert_eq!(control.unmount(b"/var", deadline()), Err(Error::Busy));
    assert_eq!(
        client.hard_link(b"/var/persist.bin", b"/var/link", deadline()),
        Err(Error::Unsupported)
    );
    assert_eq!(
        client.symlink(b"persist.bin", b"/var/link", deadline()),
        Err(Error::Unsupported)
    );
    assert_eq!(
        client.metadata(b"/var/link", deadline()),
        Err(Error::NotFound)
    );
    service_cached_attributes(&client);
    service_directory_and_unicode(&client);
    drop(file);
    client.sync(deadline()).unwrap();
    control.unmount(b"/var", deadline()).unwrap();
    mount_control_block(&control, &client, device, id);
    drop(client);
    drop(control);
    worker.join().unwrap();
}

fn service_cached_attributes(client: &fs::Client<'_>) {
    let cached = client.create("/var/cached-attributes", deadline()).unwrap();
    let alias = client.open("/var/cached-attributes", deadline()).unwrap();
    let mut metadata = cached.start_metadata().unwrap();
    assert!(metadata.call().is_none());
    assert_eq!(metadata.try_complete().unwrap().size, 0);
    cached.write_at(0, b"accepted", deadline()).unwrap();
    let growth = alias
        .start_metadata()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let allocation = client
        .statfs(b"/var/cached-attributes", deadline())
        .unwrap()
        .block_size;
    assert_eq!((growth.size, growth.blocks), (8, allocation / 512));
    let source = cached
        .start_mapping_source()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    let mut page = source.map(0, true).unwrap();
    let mut attributes = cached.metadata(deadline()).unwrap().attributes();
    attributes.permissions = 0o444;
    cached.set_attributes(attributes, deadline()).unwrap();
    let metadata = alias
        .start_metadata()
        .unwrap()
        .wait(WaitMode::Until(deadline()))
        .unwrap();
    assert_eq!(metadata.mode & 0o777, 0o444);
    assert_eq!(metadata.size, 8);
    let allocation = client
        .statfs(b"/var/cached-attributes", deadline())
        .unwrap()
        .block_size;
    assert_eq!(metadata.blocks, allocation / 512);
    assert_eq!(
        cached.write_at(8, b"denied", deadline()),
        Err(Error::ReadOnly)
    );
    assert_eq!(cached.size(deadline()).unwrap(), 8);
    page.write(0, b"modified").unwrap();
    cached.fsync(deadline()).unwrap();
    let mut stored = [0; 8];
    cached.read_at(0, &mut stored, deadline()).unwrap();
    assert_eq!(&stored, b"modified");
    attributes.permissions = 0o644;
    cached.set_attributes(attributes, deadline()).unwrap();
    drop(page);
    drop(source);
    drop(cached);
    client.unlink("/var/cached-attributes", deadline()).unwrap();
    assert_eq!(
        alias
            .start_metadata()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap()
            .links,
        0
    );
    drop(alias);
    let short = client.open("/var/data/Short.bin", deadline()).unwrap();
    let mut attributes = short.metadata(deadline()).unwrap().attributes();
    assert_eq!(attributes.modified, fs::Timestamp::default());
    assert_eq!(attributes.accessed, fs::Timestamp::default());
    attributes.permissions = 0o444;
    short.set_attributes(attributes, deadline()).unwrap();
    assert_eq!(short.write_at(0, b"x", deadline()), Err(Error::ReadOnly));
    assert_eq!(
        short.metadata(deadline()).unwrap().modified,
        fs::Timestamp::default()
    );
    attributes.permissions = 0o644;
    short.set_attributes(attributes, deadline()).unwrap();
    drop(short);
}

fn service_directory_and_unicode(client: &fs::Client<'_>) {
    client.mkdir("/var/service", deadline()).unwrap();
    let directory = client.open_directory(b"/var/service", deadline()).unwrap();
    client
        .rename("/var/service", "/var/moved", deadline())
        .unwrap();
    assert_eq!(
        directory
            .start_path()
            .unwrap()
            .wait(WaitMode::Until(deadline()))
            .unwrap(),
        b"/var/moved"
    );
    let created = client.create("/var/moved/item", deadline()).unwrap();
    created
        .write_at(511, b"service boundary", deadline())
        .unwrap();
    created.append(b"append", deadline()).unwrap();
    created.truncate(520, deadline()).unwrap();
    created.fsync(deadline()).unwrap();
    client.unlink("/var/moved/item", deadline()).unwrap();
    assert_eq!(created.metadata(deadline()).unwrap().links, 0);
    drop(created);
    drop(directory);
    client.unlink("/var/moved", deadline()).unwrap();
    let unicode = client.create("/var/service λ𐐀.txt", deadline()).unwrap();
    unicode.write_at(0, b"unicode", deadline()).unwrap();
    unicode.fsync(deadline()).unwrap();
    drop(unicode);
    let unicode = client.open("/var/service λ𐐀.txt", deadline()).unwrap();
    let mut data = [0; 7];
    unicode.read_at(0, &mut data, deadline()).unwrap();
    assert_eq!(&data, b"unicode");
    drop(unicode);
}

fn mount_control_block(
    control: &fs::Control<'_>,
    client: &fs::Client<'_>,
    device: &runtime::Handle<runtime::Channel>,
    id: u32,
) {
    let until = deadline();
    control.mount_tmpfs(b"/tmp", 0, until).unwrap();
    client.mkdir("/tmp/fat32", until).unwrap();
    let mounts = control.mount_control(until).unwrap();
    assert_eq!(
        mounts.mount_block(
            b"/tmp/fat32",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SIZE,
            Some(fs::BlockFsType::Ext4),
            until,
        ),
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        mounts.mount_block(
            b"/",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SIZE,
            Some(fs::BlockFsType::Fat32),
            until,
        ),
        Err(Error::InvalidRequest)
    );
    mounts
        .mount_block(
            b"/tmp/fat32",
            Session::open(process::task(), device, id).unwrap(),
            0,
            SIZE,
            Some(fs::BlockFsType::Fat32),
            until,
        )
        .unwrap();
    let file = client
        .create("/tmp/fat32/mount-control.txt", until)
        .unwrap();
    file.write_at(0, b"mount-control", until).unwrap();
    drop(file);
    let check = client.open("/tmp/fat32/mount-control.txt", until).unwrap();
    let mut data = [0; 13];
    assert_eq!(check.read_at(0, &mut data, until).unwrap(), 13);
    assert_eq!(&data, b"mount-control");
    drop(check);
    mounts.unmount(b"/tmp/fat32", until).unwrap();
    assert_eq!(
        client.open("/tmp/fat32/mount-control.txt", until).err(),
        Some(Error::NotFound)
    );
    control.unmount(b"/tmp", until).unwrap();
}
