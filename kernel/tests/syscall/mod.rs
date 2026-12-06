// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Native syscall scenarios run by the runtime program on real architecture backends.

use runtime::{
    Error, Rights,
    memory::{MAX_BATCH, MapMode, MapRequest, Permissions, ProtectRequest},
    process::{self, SupervisedTask},
};

const PAGE: usize = 4096;

pub fn run() {
    batches();
}

fn batches() {
    let event = process::task().event(Rights::WAIT).unwrap();
    let child = SupervisedTask::new_restricted(process::task()).unwrap();
    let frames = process::task()
        .allocate(
            (MAX_BATCH + 2) as u64,
            Rights::READ_WRITE | Rights::MAP | Rights::DUPLICATE,
        )
        .unwrap();
    let base = child.task().address_range().unwrap().start;
    let request = |index: usize| MapRequest {
        allocation: frames.borrow().raw(),
        frame_offset: index as u64,
        frame_count: 1,
        address: (base + index * 2 * PAGE) as u64,
        mode: MapMode {
            permissions: Permissions::ReadWrite,
            leaf_level: 0,
        },
    };
    child.map_batch(&[]).unwrap();
    child.protect_batch(&[]).unwrap();
    let requests: alloc::vec::Vec<_> = (0..MAX_BATCH).map(request).collect();
    child.map_batch(&requests).unwrap();
    assert_eq!(frames.state().unwrap().mappings, MAX_BATCH as u64);
    let tail = request(MAX_BATCH);
    let error = child
        .map_batch(&[tail, requests[0], request(MAX_BATCH + 1)])
        .unwrap_err();
    assert_eq!(error.error, Error::Kernel(abi::Error::Busy));
    assert_eq!(error.completed, 1);
    assert_eq!(frames.state().unwrap().mappings, (MAX_BATCH + 1) as u64);
    assert!(
        child
            .task()
            .query(request(MAX_BATCH + 1).address as usize)
            .unwrap()
            .is_none()
    );
    let protection = |address| ProtectRequest {
        address,
        length: PAGE as u64,
        permissions: Permissions::ReadOnly,
    };
    let error = child
        .protect_batch(&[
            protection(base as u64),
            protection((base + PAGE) as u64),
            protection(tail.address),
        ])
        .unwrap_err();
    assert_eq!(error.error, Error::Kernel(abi::Error::BadAddress));
    assert_eq!(error.completed, 1);
    assert_eq!(
        child.task().query(base).unwrap().unwrap().permissions,
        Some(Permissions::ReadOnly)
    );
    assert_eq!(
        child
            .task()
            .query(tail.address as usize)
            .unwrap()
            .unwrap()
            .permissions,
        Some(Permissions::ReadWrite)
    );
    let mut invalid = request(MAX_BATCH + 1);
    invalid.mode.leaf_level = 2;
    let error = child.map_batch(&[invalid]).unwrap_err();
    assert_eq!(error.error, Error::Kernel(abi::Error::InvalidArgument));
    assert_eq!(error.completed, 0);
    assert_eq!(frames.state().unwrap().mappings, (MAX_BATCH + 1) as u64);
    let restricted = frames.try_clone(Rights::READ | Rights::MAP).unwrap();
    invalid = request(MAX_BATCH + 1);
    invalid.allocation = restricted.borrow().raw();
    let error = child.map_batch(&[invalid]).unwrap_err();
    assert_eq!(error.error, Error::Kernel(abi::Error::Denied));
    assert_eq!(error.completed, 0);
    invalid.allocation = event.borrow().raw();
    let error = child.map_batch(&[invalid]).unwrap_err();
    assert_eq!(error.error, Error::Kernel(abi::Error::WrongType));
    assert_eq!(error.completed, 0);
    assert!(
        child
            .task()
            .query(invalid.address as usize)
            .unwrap()
            .is_none()
    );
    let protections: alloc::vec::Vec<_> = requests
        .iter()
        .map(|request| protection(request.address))
        .collect();
    child.protect_batch(&protections).unwrap();
    assert_eq!(frames.state().unwrap().mappings, (MAX_BATCH + 1) as u64);
    for index in 0..=MAX_BATCH {
        let start = request(index).address as usize;
        child.unmap(start..start + PAGE).unwrap();
    }
    assert_eq!(frames.state().unwrap().mappings, 0);
}
