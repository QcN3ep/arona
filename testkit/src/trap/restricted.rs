// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use abi::restricted::{RESTRICTED_END, SUPERVISOR_BASE, SUPERVISOR_END};
use kernel::{
    hardware::mmu::{PAGE_SIZE, PagePermissions},
    memory::{MappingOptions, MemoryError, VirtRange},
    task::{Task, TaskError},
    trap::port::ForwardError,
};

pub(super) fn verify() {
    let owner = Task::new().unwrap();
    let supervisor = owner.create_child().unwrap();
    assert_eq!(
        supervisor.restrict_bounds(VirtRange {
            start: SUPERVISOR_BASE as usize + 1,
            end: SUPERVISOR_END as usize,
        }),
        Err(TaskError::Memory(MemoryError::InvalidRequest))
    );
    supervisor
        .restrict_bounds(VirtRange {
            start: SUPERVISOR_BASE as usize,
            end: SUPERVISOR_END as usize,
        })
        .unwrap();
    let frame = supervisor.allocate_frames(1).unwrap();
    let mapped = supervisor
        .map(
            &frame,
            0..1,
            MappingOptions::new(PagePermissions::ReadWrite),
        )
        .unwrap();
    assert!(mapped.start >= SUPERVISOR_BASE as usize && mapped.end <= SUPERVISOR_END as usize);
    assert_eq!(
        supervisor.restrict_bounds(VirtRange {
            start: 0x1_0000,
            end: RESTRICTED_END as usize,
        }),
        Err(TaskError::Memory(MemoryError::InvalidRequest))
    );

    let unbounded = owner.create_child().unwrap();
    assert!(matches!(
        unbounded.create_restricted(),
        Err(ForwardError::InvalidState)
    ));
    unbounded.terminate(0);
    let _ = unbounded.wait();

    let guest = owner.create_child().unwrap();
    guest
        .restrict_bounds(VirtRange {
            start: 0x1_0000,
            end: RESTRICTED_END as usize,
        })
        .unwrap();
    let restricted = guest.create_restricted().unwrap();
    assert_eq!(
        restricted.register_size(abi::register::GENERAL).unwrap(),
        abi::register::General::SIZE
    );
    let mut general = [0u8; abi::register::General::SIZE];
    restricted
        .read_registers(abi::register::GENERAL, &mut general)
        .unwrap();
    assert_eq!(abi::register::General::decode(&general).pc, 0);

    let fast_page = supervisor.allocate_frames(1).unwrap();
    guest.bind_fast_page(Some(&fast_page)).unwrap();
    let two_pages = supervisor.allocate_frames(2).unwrap();
    assert_eq!(
        guest.bind_fast_page(Some(&two_pages)),
        Err(TaskError::Memory(MemoryError::InvalidRequest))
    );
    guest.bind_fast_page(None).unwrap();

    drop(restricted);
    guest.terminate(0);
    let _ = guest.wait();
    supervisor
        .unmap(VirtRange {
            start: mapped.start,
            end: mapped.start + PAGE_SIZE,
        })
        .unwrap();
    supervisor.terminate(0);
    let _ = supervisor.wait();
    owner.terminate(0);
    let _ = owner.wait();
}
