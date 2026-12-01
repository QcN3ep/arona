// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use devmgr::{
    Error,
    block::{self, Block, Configuration, Session},
};
use runtime::{
    DeviceSet, Handle, ObjectType, Rights,
    ipc::{self, WaitItem, WaitMode},
    process, thread,
};

pub fn run(devices: &Handle<DeviceSet>, id: u32, group: u32, configuration: Configuration) {
    let grant = devices
        .claim_group(group, ObjectType::Device.supported_rights())
        .unwrap();
    let domain = grant
        .create_dma(id, ObjectType::DmaDomain.supported_rights())
        .unwrap();
    let event = process::task()
        .event(ObjectType::Event.supported_rights())
        .unwrap();
    let rights = Rights::READ_WRITE | Rights::WAIT;
    let (control, server) = process::task().channel(rights, rights).unwrap();
    let worker = thread::spawn(move || {
        let mut block =
            Block::new(configuration, &grant, &domain, &event, process::task()).unwrap();
        block::service::run(&mut block, &event, &server, id).unwrap();
        domain.revoke().unwrap();
    })
    .unwrap();
    assert!(matches!(
        Session::open(process::task(), &control, id + 1000),
        Err(Error::Unsupported)
    ));
    let mut session = Session::start_open(process::task(), &control, id)
        .unwrap()
        .wait(WaitMode::Until(deadline().unwrap()))
        .unwrap();
    let concurrent = Session::open(process::task(), &control, id).unwrap();
    assert_eq!(concurrent.info().unwrap(), session.info().unwrap());
    drop(concurrent);
    let info = exercise(&session);
    let output = super::frames();
    drop(session);
    session = reconnect(&control, id);
    assert_eq!(session.info().unwrap(), info);
    // Closing a concurrent session cancels its requests asynchronously. The new
    // session can open before those requests return their shared queue slots.
    let until = deadline().unwrap();
    loop {
        match session.read(1, 0, &output, 0, info.block_size as usize) {
            Ok(()) => break,
            Err(Error::Busy) => {
                assert!(thread::now_ns().unwrap() < until);
                thread::yield_now().unwrap();
            }
            Err(error) => panic!("block read after reconnect failed: {error:?}"),
        }
    }
    assert_eq!(
        session.acknowledge(1, deadline()).unwrap(),
        super::success(info.block_size as usize)
    );
    // When the supervisor closes the control channel, the service must still drain in-flight requests of the current session.
    session
        .read(2, 0, &output, 0, info.block_size as usize)
        .unwrap();
    drop(control);
    worker.join().unwrap();
    assert!(session.acknowledge(2, deadline()).is_err());
    drop(session);
    drop(
        devices
            .claim_group(group, ObjectType::Device.supported_rights())
            .unwrap(),
    );
}

fn reconnect(control: &Handle<runtime::Channel>, id: u32) -> Session {
    let deadline = deadline().unwrap();
    loop {
        match Session::open(process::task(), control, id) {
            Ok(session) => return session,
            Err(Error::Busy) => {
                assert!(thread::now_ns().unwrap() < deadline);
                thread::yield_now().unwrap();
            }
            Err(error) => panic!("block session reconnect failed: {error:?}"),
        }
    }
}

fn deadline() -> Option<u64> {
    Some(thread::now_ns().unwrap() + 10 * super::SECOND)
}

fn exercise(session: &Session) -> block::Info {
    let info = session
        .start_info()
        .unwrap()
        .wait(WaitMode::Until(deadline().unwrap()))
        .unwrap();
    if info.read_only {
        exercise_read_only(session, info);
        return info;
    }
    bulk_transfers(session);
    let mut input = super::frames();
    input.write(0, &[0x79; 4096]).unwrap();
    let output = super::frames();
    let mut write = session.start_write(1, 4096, &input, 0, 4096).unwrap();
    let mut flush = session.start_flush(2).unwrap();
    let mut read = session.start_read(3, 4096, &output, 0, 4096).unwrap();
    ipc::wait_many(
        &[
            WaitItem::new(write.call(), ipc::READABLE),
            WaitItem::new(flush.call(), ipc::READABLE),
            WaitItem::new(read.call(), ipc::READABLE),
        ],
        WaitMode::Until(deadline().unwrap()),
    )
    .unwrap();
    write.wait(WaitMode::Until(deadline().unwrap())).unwrap();
    flush.wait(WaitMode::Until(deadline().unwrap())).unwrap();
    read.wait(WaitMode::Until(deadline().unwrap())).unwrap();
    let mut first = session.start_acknowledge(3).unwrap();
    let mut second = session.start_acknowledge(1).unwrap();
    let mut third = session.start_acknowledge(2).unwrap();
    assert_eq!(
        first.wait(WaitMode::Until(deadline().unwrap())).unwrap(),
        super::success(4096)
    );
    assert_eq!(
        second.wait(WaitMode::Until(deadline().unwrap())).unwrap(),
        super::success(4096)
    );
    assert_eq!(
        third.wait(WaitMode::Until(deadline().unwrap())).unwrap(),
        super::success(0)
    );
    assert_eq!(
        session
            .start_cancel(3)
            .unwrap()
            .wait(WaitMode::Until(deadline().unwrap())),
        Err(Error::NotFound)
    );
    let mut bytes = [0; 4096];
    output.read(0, &mut bytes).unwrap();
    assert_eq!(bytes, [0x79; 4096]);
    assert_eq!(session.try_acknowledge(3), Err(Error::NotFound));
    assert_eq!(
        session.read(4, 1, &output, 0, 512),
        Err(Error::InvalidRequest)
    );
    for id in 1000..1008 {
        session
            .read(id, 0, &output, 0, info.block_size as usize)
            .unwrap();
        let mut acknowledgement = session.start_acknowledge(id).unwrap();
        match acknowledgement.cancel() {
            Ok(()) => {
                assert_eq!(
                    acknowledgement.wait(WaitMode::Until(deadline().unwrap())),
                    Err(Error::Runtime(runtime::Error::Kernel(
                        runtime::KernelError::Cancelled
                    )))
                );
                let until = deadline().unwrap();
                loop {
                    match session.acknowledge(id, Some(until)) {
                        Ok(completion) => {
                            assert_eq!(completion, super::success(info.block_size as usize));
                            break;
                        }
                        Err(Error::Busy) => {
                            assert!(thread::now_ns().unwrap() < until);
                            thread::yield_now().unwrap();
                        }
                        Err(error) => {
                            panic!("acknowledgement after cancellation failed: {error:?}")
                        }
                    }
                }
            }
            Err(Error::Runtime(runtime::Error::Kernel(runtime::KernelError::InvalidState))) => {
                assert_eq!(
                    acknowledgement
                        .wait(WaitMode::Until(deadline().unwrap()))
                        .unwrap(),
                    super::success(info.block_size as usize)
                );
            }
            Err(error) => panic!("acknowledgement cancellation failed: {error:?}"),
        }
        assert_eq!(session.try_acknowledge(id), Err(Error::NotFound));
    }
    for id in 0..info.max_requests as u64 {
        session.read(id, 0, &output, 0, 512).unwrap();
    }
    assert_eq!(session.read(100, 0, &output, 0, 512), Err(Error::Busy));
    for id in 0..info.max_requests as u64 {
        session.acknowledge(id, deadline()).unwrap();
    }
    for id in 0..info.max_requests as u64 {
        session.read(id, 0, &output, 0, 512).unwrap();
    }
    info
}

fn bulk_transfers(session: &Session) {
    let length = 128 * 1024;
    let mut input = process::task()
        .allocate(
            (length / 4096 + 1) as u64,
            Rights::READ_WRITE | Rights::DUPLICATE | Rights::TRANSFER,
        )
        .unwrap();
    let mut output = process::task()
        .allocate(
            (length / 4096 + 1) as u64,
            Rights::READ_WRITE | Rights::DUPLICATE | Rights::TRANSFER,
        )
        .unwrap();
    let bytes: alloc::vec::Vec<_> = (0..length).map(|index| (index % 251) as u8).collect();
    input.write(4096, &bytes).unwrap();
    output.write(0, &[0x23; 4096]).unwrap();
    assert_eq!(
        session.write(4000, 65536, &input, 0, length + 4096 + 512),
        Err(Error::InvalidRequest)
    );
    assert_eq!(session.try_acknowledge(4000), Err(Error::NotFound));
    session.write(4000, 65536, &input, 4096, length).unwrap();
    assert_eq!(
        session.acknowledge_many(&[4000, 4000], deadline()),
        Err(Error::InvalidRequest)
    );
    assert_eq!(
        session.acknowledge_many(&[4000, 4999], deadline()),
        Err(Error::NotFound)
    );
    session.flush(4001).unwrap();
    session.read(4002, 65536, &output, 4096, length).unwrap();
    assert_eq!(
        session
            .acknowledge_many(&[4002, 4000, 4001], deadline())
            .unwrap(),
        alloc::vec![
            super::success(length),
            super::success(length),
            super::success(0)
        ]
    );
    let mut received = alloc::vec![0; length];
    output.read(4096, &mut received).unwrap();
    assert_eq!(received, bytes);
    let mut prefix = [0; 4096];
    output.read(0, &mut prefix).unwrap();
    assert_eq!(prefix, [0x23; 4096]);
    assert_eq!(session.try_acknowledge(4000), Err(Error::NotFound));
}

fn exercise_read_only(session: &Session, info: block::Info) {
    let input = super::frames();
    assert_eq!(
        session.write(1, 0, &input, 0, info.block_size as usize),
        Err(Error::ReadOnly)
    );
    assert_eq!(
        session
            .start_write(2, 0, &input, 0, info.block_size as usize)
            .unwrap()
            .wait(WaitMode::Until(deadline().unwrap())),
        Err(Error::ReadOnly)
    );
    assert_eq!(session.try_acknowledge(1), Err(Error::NotFound));
    assert_eq!(session.try_acknowledge(2), Err(Error::NotFound));
    assert_eq!(session.info().unwrap(), info);
}
