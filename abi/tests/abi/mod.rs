// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Host integration tests for ABI types, rights, methods, and wire encodings.

use abi::{
    Error, Handle, ObjectType, Return, Rights, info,
    ipc::{HandleDescriptor, Message, WaitItem},
    memory::{AddressMode, AddressQuery, AddressRegion, MapMode, Permissions, RegionKind},
    method,
};

#[test]
fn error_and_return_boundaries() {
    assert_eq!(Error::from_raw(0), None);
    for raw in 1..=17 {
        let error = Error::from_raw(raw).expect("valid ABI error code");
        assert_eq!(error as u64, raw);
        let failure = Return::failure(error, [raw, 99]);
        assert_eq!(failure.status, raw);
        assert_eq!(failure.values, [raw, 99]);
    }
    assert_eq!(Error::from_raw(18), None);
    assert_eq!(Error::from_raw(u64::MAX), None);

    let success = Return::success([7, 11]);
    assert_eq!(success.status, 0);
    assert_eq!(success.values, [7, 11]);
}

#[test]
fn rights_validation_and_operations() {
    assert_eq!(Rights::from_bits(0), Some(Rights::NONE));
    let combined = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    assert_eq!(Rights::from_bits(combined.bits()), Some(combined));
    assert!(combined.contains(Rights::READ_WRITE));
    assert!(combined.contains(Rights::MAP));
    assert!(!combined.contains(Rights::EXECUTE));

    for unused_bit in [15, 22, 30, 63] {
        assert_eq!(Rights::from_bits(1 << unused_bit), None);
        assert_eq!(Rights::from_bits(combined.bits() | (1 << unused_bit)), None);
    }
    assert_eq!(Rights::from_bits(u64::MAX), None);
}

#[test]
fn object_type_and_supported_rights() {
    assert_eq!(ObjectType::from_raw(0), None);
    for raw in 1..=18 {
        let kind = ObjectType::from_raw(raw).expect("valid object type");
        assert_eq!(kind as u64, raw);
    }
    assert_eq!(ObjectType::from_raw(19), None);

    let restricted_rights = ObjectType::Restricted.supported_rights();
    assert!(
        restricted_rights.contains(Rights::DUPLICATE | Rights::TRANSFER | Rights::READ_SET_STATE)
    );
    assert!(!restricted_rights.contains(Rights::WRITE));

    let reply_rights = ObjectType::Reply.supported_rights();
    assert!(reply_rights.contains(Rights::TRANSFER | Rights::WRITE));
    assert!(!reply_rights.contains(Rights::DUPLICATE));

    let clock_rights = ObjectType::Clock.supported_rights();
    assert!(clock_rights.contains(Rights::DUPLICATE | Rights::TRANSFER | Rights::READ));
    assert!(!clock_rights.contains(Rights::WRITE));

    let info_rights = ObjectType::SystemInfo.supported_rights();
    assert!(info_rights.contains(Rights::DUPLICATE | Rights::TRANSFER | Rights::READ));
    assert!(!info_rights.contains(Rights::WRITE));
}

#[test]
fn method_rights_and_argument_counts() {
    assert_eq!(
        method::required_rights(ObjectType::Task, method::INFO, info::HANDLE),
        Some(Rights::NONE)
    );
    assert_eq!(
        method::required_rights(ObjectType::Task, method::INFO, info::task::ADDRESS_SPACE),
        Some(Rights::MAP_MEMORY)
    );
    assert_eq!(
        method::required_rights(ObjectType::Task, method::INFO, 999),
        None
    );
    assert_eq!(
        method::required_rights(ObjectType::Reply, method::CLOSE, 0),
        Some(Rights::NONE)
    );
    assert_eq!(
        method::required_rights(ObjectType::Channel, method::DUPLICATE, 0),
        Some(Rights::DUPLICATE)
    );
    assert_eq!(
        method::required_rights(ObjectType::Channel, method::channel::CALL, 0),
        Some(Rights::READ_WRITE)
    );
    assert_eq!(
        method::required_rights(ObjectType::Channel, method::channel::REPLY_RECEIVE, 0),
        Some(Rights::READ_WRITE)
    );
    assert_eq!(
        method::argument_count(ObjectType::Channel, method::channel::REPLY_RECEIVE),
        Some(5)
    );
    assert_eq!(
        method::required_rights(ObjectType::Clock, method::channel::SEND, 0),
        None
    );

    assert_eq!(
        method::argument_count(ObjectType::Task, method::INFO),
        Some(5)
    );
    assert_eq!(
        method::argument_count(ObjectType::Task, method::CLOSE),
        Some(0)
    );
    assert_eq!(
        method::argument_count(ObjectType::Task, method::DUPLICATE),
        Some(1)
    );
    assert_eq!(
        method::argument_count(ObjectType::Task, method::task::MAP),
        Some(5)
    );
    assert_eq!(
        method::argument_count(ObjectType::Task, method::task::CLONE_FRAMES),
        Some(5)
    );
    assert_eq!(
        method::required_rights(ObjectType::Task, method::task::CLONE_FRAMES, 0),
        Some(Rights::FRAME_ALLOCATE)
    );
    assert_eq!(
        method::argument_count(ObjectType::Restricted, method::restricted::ENTER),
        Some(5)
    );
    assert_eq!(
        method::required_rights(ObjectType::Restricted, method::restricted::ENTER, 0),
        Some(Rights::READ_SET_STATE)
    );
    assert_eq!(
        method::required_rights(
            ObjectType::Restricted,
            method::INFO,
            info::restricted::REGISTERS
        ),
        Some(Rights::READ)
    );
    assert_eq!(
        method::argument_count(ObjectType::SystemInfo, method::task::MAP),
        None
    );
}

#[test]
fn ipc_message_and_wait_item_wire_roundtrip() {
    let mut message = Message::new(42);
    message.word_count = 3;
    message.words[0] = 10;
    message.words[1] = 20;
    message.words[2] = u64::MAX;
    message.handle_count = 1;
    message.handles[0] = Some(HandleDescriptor {
        handle: Handle::from_raw(9),
        kind: ObjectType::Event as u64,
        rights: Rights::WAIT.union(Rights::SIGNAL),
    });
    message.has_reply = true;

    let encoded = message.encode().expect("valid message");
    let decoded = Message::decode(&encoded).expect("valid encoded message");
    assert_eq!(decoded.tag, 42);
    assert_eq!(decoded.word_count, 3);
    assert_eq!(decoded.words[..3], [10, 20, u64::MAX]);
    assert_eq!(decoded.handle_count, 1);
    let descriptor = decoded.handles[0].expect("handle present");
    assert_eq!(descriptor.handle, Handle::from_raw(9));
    assert_eq!(descriptor.kind, ObjectType::Event as u64);
    assert_eq!(descriptor.rights, Rights::WAIT | Rights::SIGNAL);
    assert!(decoded.has_reply);

    let mut bad_words = message;
    bad_words.word_count = 9;
    assert_eq!(bad_words.encode(), Err(Error::InvalidArgument));

    let mut missing_handle = message;
    missing_handle.handles[0] = None;
    assert_eq!(missing_handle.encode(), Err(Error::InvalidArgument));

    let mut corrupt = encoded;
    corrupt[24..32].copy_from_slice(&2u64.to_le_bytes());
    assert!(matches!(
        Message::decode(&corrupt),
        Err(Error::InvalidArgument)
    ));

    let mut bad_rights = encoded;
    bad_rights[112..120].copy_from_slice(&(1u64 << 30).to_le_bytes());
    assert!(matches!(
        Message::decode(&bad_rights),
        Err(Error::InvalidArgument)
    ));

    let item = WaitItem {
        handle: Handle::from_raw(123),
        conditions: abi::ipc::READABLE | abi::ipc::PEER_CLOSED,
    };
    let decoded_item = WaitItem::decode(&item.encode());
    assert_eq!(decoded_item.handle, Handle::from_raw(123));
    assert_eq!(
        decoded_item.conditions,
        abi::ipc::READABLE | abi::ipc::PEER_CLOSED
    );
}

#[test]
fn memory_wire_types_validate_inputs() {
    let query = AddressQuery {
        mode: AddressMode::Containing,
        address: 0x4000,
    };
    let decoded_query = AddressQuery::decode(&query.encode()).expect("valid query");
    assert_eq!(decoded_query.mode, AddressMode::Containing);
    assert_eq!(decoded_query.address, 0x4000);

    let mut bad_bounds = [0u8; AddressQuery::SIZE];
    bad_bounds[8..16].copy_from_slice(&1u64.to_le_bytes());
    assert!(matches!(
        AddressQuery::decode(&bad_bounds),
        Err(Error::InvalidArgument)
    ));

    let region = AddressRegion {
        start: 0x1000,
        end: 0x3000,
        kind: RegionKind::Mapping,
        permissions: Some(Permissions::ReadExecute),
        leaf_level: 0,
    };
    let decoded_region = AddressRegion::decode(&region.encode()).expect("valid region");
    assert_eq!(decoded_region.start, 0x1000);
    assert_eq!(decoded_region.end, 0x3000);
    assert_eq!(decoded_region.kind, RegionKind::Mapping);
    assert_eq!(decoded_region.permissions, Some(Permissions::ReadExecute));

    let empty_region = AddressRegion {
        start: 0x3000,
        end: 0x3000,
        kind: RegionKind::Reserved,
        permissions: None,
        leaf_level: 0,
    };
    assert!(matches!(
        AddressRegion::decode(&empty_region.encode()),
        Err(Error::InvalidArgument)
    ));

    let mode = MapMode {
        permissions: Permissions::ReadWrite,
        leaf_level: 1,
    };
    assert_eq!(MapMode::decode(mode.encode()), Some(mode));
    assert_eq!(MapMode::decode(0x1_0001), None);
    assert_eq!(MapMode::decode(0), None);
}
