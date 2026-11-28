// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Exercise the file protocol through the actual service and a real block driver.

use super::disk;
use fs::{Client, Control, File, ReadAt};
use runtime::{Rights, process, thread};
use testkit::perf::Perf;

pub struct Fixture {
    client: Option<Client<'static>>,
    control: Option<Control<'static>>,
    worker: Option<thread::JoinHandle<()>>,
    driver: Option<disk::Driver>,
}

pub fn deadline() -> u64 {
    thread::now_ns().unwrap() + 30_000_000_000
}

impl Fixture {
    pub fn new(kind: &str) -> Self {
        let (channel, server) = process::task()
            .channel(
                Rights::READ_WRITE | Rights::WAIT,
                Rights::READ | Rights::WAIT,
            )
            .unwrap();
        let worker = thread::Builder::new()
            .stack_size(64 * 1024)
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
            Control::start(process::task(), channel, frames, archive.len(), deadline()).unwrap();
        let driver = if kind == "tmpfs" {
            control.mount_tmpfs(b"/data", 0, deadline()).unwrap();
            None
        } else {
            let (session, driver) = disk::Driver::session();
            let capacity = session.info().unwrap().capacity;
            control
                .mount(b"/data", session, 0, capacity, deadline())
                .unwrap();
            Some(driver)
        };
        let client = control.connect(deadline()).unwrap();
        Self {
            client: Some(client),
            control: Some(control),
            worker: Some(worker),
            driver,
        }
    }

    pub fn client(&self) -> &Client<'static> {
        self.client.as_ref().unwrap()
    }

    pub fn sample(&self) -> File<'static> {
        let file = self.client().create("/data/sample", deadline()).unwrap();
        let bytes: alloc::vec::Vec<_> = (0..65536).map(|index| (index % 251) as u8).collect();
        assert_eq!(file.write_at(0, &bytes, deadline()).unwrap(), bytes.len());
        file.fsync(deadline()).unwrap();
        file
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        drop(self.client.take());
        self.control
            .as_ref()
            .unwrap()
            .unmount(b"/data", deadline())
            .unwrap();
        drop(self.control.take());
        self.worker.take().unwrap().join().unwrap();
        drop(self.driver.take());
    }
}

pub fn read(perf: &mut Perf, kind: &str, length: usize) {
    let fixture = Fixture::new(kind);
    let file = fixture.sample();
    let mut output = alloc::vec![0; length];
    assert_eq!(file.read_at(0, &mut output, deadline()).unwrap(), length);
    perf.iter(|| {
        file.read_at(0, core::hint::black_box(&mut output), deadline())
            .unwrap()
    });
    for (index, byte) in output.iter().enumerate() {
        assert_eq!(*byte, (index % 251) as u8);
    }
    drop(file);
}

pub fn write(perf: &mut Perf, kind: &str, sync: bool) {
    let fixture = Fixture::new(kind);
    let file = fixture.sample();
    let bytes = alloc::vec![0xa7; if sync { 65536 } else { 1024 }];
    assert_eq!(file.write_at(0, &bytes, deadline()).unwrap(), bytes.len());
    file.fsync(deadline()).unwrap();
    perf.iter(|| {
        assert_eq!(
            file.write_at(0, core::hint::black_box(&bytes), deadline())
                .unwrap(),
            bytes.len()
        );
        if sync {
            file.fsync(deadline()).unwrap();
        }
    });
    file.fsync(deadline()).unwrap();
    let mut output = alloc::vec![0; bytes.len()];
    assert_eq!(
        file.read_at(0, &mut output, deadline()).unwrap(),
        bytes.len()
    );
    assert_eq!(output, bytes);
    drop(file);
}

/// Traverse a working set larger than the original retained window coverage.
pub fn scan(perf: &mut Perf, kind: &str, random: bool) {
    let fixture = Fixture::new(kind);
    let file = fixture.client().create("/data/scan", deadline()).unwrap();
    let block = alloc::vec![0x6d; 65536];
    let size = if random { 4 * 1024 * 1024 } else { 1024 * 1024 };
    for offset in (0..size).step_by(block.len()) {
        assert_eq!(
            file.write_at(offset, &block, deadline()).unwrap(),
            block.len()
        );
    }
    file.fsync(deadline()).unwrap();
    let mut bytes = [0; 1024];
    perf.iter(|| {
        let step = if random { 4096 } else { bytes.len() };
        for index in 0..size / step {
            let offset = if random {
                index * 17 * step % size
            } else {
                index * step
            };
            assert_eq!(
                file.read_at(offset, &mut bytes, deadline()).unwrap(),
                bytes.len()
            );
        }
    });
    assert_eq!(bytes, [0x6d; 1024]);
}

pub fn grow_block(perf: &mut Perf, kind: &str) {
    let fixture = Fixture::new(kind);
    let file = fixture
        .client()
        .create("/data/grow-block", deadline())
        .unwrap();
    let bytes = [0x7c; 1024];
    let mut end = 0;
    perf.iter(|| {
        for _ in 0..64 {
            assert_eq!(file.write_at(end, &bytes, deadline()).unwrap(), bytes.len());
            end += bytes.len();
        }
    });
    file.fsync(deadline()).unwrap();
    assert_eq!(file.size(deadline()).unwrap(), end);
    let mut output = [0; 1024];
    file.read_exact_at(end - output.len(), &mut output).unwrap();
    assert_eq!(output, bytes);
}

/// Create a batch of short-lived files before any explicit durability boundary.
pub fn temporary_files(perf: &mut Perf, kind: &str, size: usize) {
    let fixture = Fixture::new(kind);
    let bytes = alloc::vec![0x5c; size];
    perf.iter(|| {
        for index in 0..32 {
            let path = alloc::format!("/data/temporary-{index}");
            let file = fixture.client().create(&path, deadline()).unwrap();
            if size != 0 {
                assert_eq!(file.write_at(0, &bytes, deadline()).unwrap(), size);
            }
            assert_eq!(file.size(deadline()).unwrap(), size);
        }
        for index in 0..32 {
            let path = alloc::format!("/data/temporary-{index}");
            fixture.client().unlink(&path, deadline()).unwrap();
        }
    });
    fixture.client().sync(deadline()).unwrap();
}

macro_rules! service_cases {
    ($kind:literal) => {
        #[testkit::kperf]
        fn service_temporary_32_empty(perf: &mut Perf) {
            service::temporary_files(perf, $kind, 0);
        }
        #[testkit::kperf]
        fn service_temporary_32_1kib(perf: &mut Perf) {
            service::temporary_files(perf, $kind, 1024);
        }
        #[testkit::kperf]
        fn service_temporary_32_4kib(perf: &mut Perf) {
            service::temporary_files(perf, $kind, 4096);
        }
        #[testkit::kperf]
        fn service_temporary_32_10kib(perf: &mut Perf) {
            service::temporary_files(perf, $kind, 10240);
        }
        #[testkit::kperf]
        fn service_scan_1mib(perf: &mut Perf) {
            service::scan(perf, $kind, false);
        }
        #[testkit::kperf]
        fn service_random_4mib(perf: &mut Perf) {
            service::scan(perf, $kind, true);
        }
        #[testkit::kperf]
        fn service_grow_block_1kib(perf: &mut Perf) {
            service::grow_block(perf, $kind);
        }
        #[testkit::kperf]
        fn service_metadata_held(perf: &mut Perf) {
            let fixture = service::Fixture::new($kind);
            let file = fixture.sample();
            let expected = file.metadata(service::deadline()).unwrap();
            perf.iter(|| assert_eq!(file.metadata(service::deadline()).unwrap(), expected));
        }
        #[testkit::kperf]
        fn service_read_1kib(perf: &mut Perf) {
            service::read(perf, $kind, 1024);
        }
        #[testkit::kperf]
        fn service_read_64kib(perf: &mut Perf) {
            service::read(perf, $kind, 65536);
        }
        #[testkit::kperf]
        fn service_overwrite_1kib(perf: &mut Perf) {
            service::write(perf, $kind, false);
        }
        #[testkit::kperf]
        fn service_overwrite_sync_64kib(perf: &mut Perf) {
            service::write(perf, $kind, true);
        }
        #[testkit::kperf]
        fn service_cold_read_4kib(perf: &mut Perf) {
            let fixture = service::Fixture::new($kind);
            let sample = fixture.sample();
            let mut output = [0; 4096];
            perf.iter(|| {
                let file = fixture
                    .client()
                    .open("/data/sample", service::deadline())
                    .unwrap();
                assert_eq!(
                    file.read_at(0, &mut output, service::deadline()).unwrap(),
                    output.len()
                );
            });
            for (index, byte) in output.iter().enumerate() {
                assert_eq!(*byte, (index % 251) as u8);
            }
            drop(sample);
        }
        #[testkit::kperf]
        fn service_grow_1kib(perf: &mut Perf) {
            let fixture = service::Fixture::new($kind);
            let file = fixture
                .client()
                .create("/data/growing", service::deadline())
                .unwrap();
            let bytes = [0x79; 1024];
            let mut length = 0;
            perf.iter(|| {
                assert_eq!(
                    file.write_at(length, &bytes, service::deadline()).unwrap(),
                    bytes.len()
                );
                length += bytes.len();
            });
            file.fsync(service::deadline()).unwrap();
            assert_eq!(file.size(service::deadline()).unwrap(), length);
            drop(file);
        }
        #[testkit::kperf]
        fn service_metadata(perf: &mut Perf) {
            let fixture = service::Fixture::new($kind);
            let file = fixture.sample();
            let expected = file.metadata(service::deadline()).unwrap();
            perf.iter(|| {
                fixture
                    .client()
                    .metadata(b"/data/sample", service::deadline())
                    .unwrap()
            });
            assert_eq!(file.metadata(service::deadline()).unwrap(), expected);
            drop(file);
        }
    };
}
