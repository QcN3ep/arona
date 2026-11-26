// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Host integration tests for MBR partition table parsing.

use devmgr::mbr::{Partition, SECTOR_SIZE, parse};

fn write_entry(
    sector: &mut [u8; 512],
    slot: usize,
    status: u8,
    kind: u8,
    start_lba: u32,
    sectors: u32,
) {
    let offset = 446 + slot * 16;
    sector[offset] = status;
    sector[offset + 4] = kind;
    sector[offset + 8..offset + 12].copy_from_slice(&start_lba.to_le_bytes());
    sector[offset + 12..offset + 16].copy_from_slice(&sectors.to_le_bytes());
}

fn empty_mbr() -> [u8; 512] {
    let mut sector = [0u8; 512];
    sector[510] = 0x55;
    sector[511] = 0xaa;
    sector
}

#[test]
fn rejects_short_buffers_and_missing_signature() {
    let short = [0u8; 511];
    assert_eq!(parse(&short, 1024 * SECTOR_SIZE), [None; 4]);

    let mut missing_sig = [0u8; 512];
    write_entry(&mut missing_sig, 0, 0x80, 0x83, 2048, 4096);
    assert_eq!(parse(&missing_sig, 100_000 * SECTOR_SIZE), [None; 4]);
}

#[test]
fn parses_active_and_inactive_primary_partitions() {
    let mut sector = empty_mbr();
    write_entry(&mut sector, 0, 0x80, 0x83, 2048, 4096);
    write_entry(&mut sector, 2, 0x00, 0x0c, 8192, 16384);

    let partitions = parse(&sector, 32768 * SECTOR_SIZE);
    assert_eq!(
        partitions,
        [
            Some(Partition {
                start: 2048 * SECTOR_SIZE,
                length: 4096 * SECTOR_SIZE,
            }),
            None,
            Some(Partition {
                start: 8192 * SECTOR_SIZE,
                length: 16384 * SECTOR_SIZE,
            }),
            None,
        ]
    );
}

#[test]
fn skips_invalid_and_out_of_bounds_entries_without_affecting_siblings() {
    let mut sector = empty_mbr();
    // Invalid status byte 0x01 and 0x7f.
    write_entry(&mut sector, 0, 0x01, 0x83, 1, 10);
    write_entry(&mut sector, 1, 0x7f, 0x83, 20, 10);
    // Valid entry at slot 2.
    write_entry(&mut sector, 2, 0x00, 0x83, 100, 50);
    // Zero type at slot 3.
    write_entry(&mut sector, 3, 0x80, 0x00, 200, 50);

    let partitions = parse(&sector, 1000 * SECTOR_SIZE);
    assert_eq!(
        partitions,
        [
            None,
            None,
            Some(Partition {
                start: 100 * SECTOR_SIZE,
                length: 50 * SECTOR_SIZE,
            }),
            None,
        ]
    );

    let mut bounds = empty_mbr();
    // Zero start LBA.
    write_entry(&mut bounds, 0, 0x80, 0x83, 0, 10);
    // Zero sector count.
    write_entry(&mut bounds, 1, 0x80, 0x83, 10, 0);
    // End sector exceeds capacity (10 + 91 = 101 > 100).
    write_entry(&mut bounds, 2, 0x80, 0x83, 10, 91);
    // Exact boundary fit (10 + 90 = 100 <= 100).
    write_entry(&mut bounds, 3, 0x80, 0x83, 10, 90);

    let bounded = parse(&bounds, 100 * SECTOR_SIZE);
    assert_eq!(
        bounded,
        [
            None,
            None,
            None,
            Some(Partition {
                start: 10 * SECTOR_SIZE,
                length: 90 * SECTOR_SIZE,
            }),
        ]
    );

    let mut large = empty_mbr();
    write_entry(&mut large, 0, 0x80, 0x83, u32::MAX, 2);
    write_entry(&mut large, 1, 0x80, 0x83, u32::MAX, 1);
    let capacity = (u64::from(u32::MAX) + 1) * SECTOR_SIZE;
    assert_eq!(
        parse(&large, capacity),
        [
            None,
            Some(Partition {
                start: u64::from(u32::MAX) * SECTOR_SIZE,
                length: SECTOR_SIZE,
            }),
            None,
            None,
        ]
    );
}
