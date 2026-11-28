// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use runtime::{Channel, Handle, Rights, process};

#[path = "../support/service.rs"]
mod common;
pub use common::*;

pub fn mount(control: &fs::Control<'_>, service: &Handle<Channel>) -> u32 {
    let until = deadline();
    let (id, session) = loop {
        let mut after = 0;
        let mut found = None;
        while let Some(id) =
            devmgr::device::next(service, devmgr::device::DriverKind::Block, after, until).unwrap()
        {
            after = id;
            let session = devmgr::block::Session::open(process::task(), service, id).unwrap();
            if session.info().unwrap().capacity == 16 * 1024 * 1024 {
                found = Some((id, session));
                break;
            }
        }
        if let Some(found) = found {
            break found;
        }
        assert!(
            runtime::thread::now_ns().unwrap() < until,
            "missing test block device"
        );
        runtime::thread::yield_now().unwrap();
    };
    control
        .mount(b"/var", session, 0, 16 * 1024 * 1024, deadline())
        .unwrap();
    id
}

pub fn resources(
    service: &Handle<Channel>,
    kernel_log: &Handle<runtime::KernelLog>,
    system: &Handle<runtime::SystemInfo>,
    generator: &Handle<runtime::Entropy>,
    reserved: Option<u32>,
) -> linux::Services<'static> {
    let until = deadline();
    let device = |kind| {
        loop {
            if let Some(id) = devmgr::device::next(service, kind, 0, until).unwrap() {
                break id;
            }
            assert!(runtime::thread::now_ns().unwrap() < until);
            runtime::thread::yield_now().unwrap();
        }
    };
    linux::Services {
        loads: Default::default(),
        system: Some(system.try_clone(Rights::READ | Rights::TRANSFER).unwrap()),
        generator: Some(
            generator
                .try_clone(Rights::READ | Rights::TRANSFER)
                .unwrap(),
        ),
        net: None,
        mounts: None,
        devices: Some(
            service
                .try_clone(
                    runtime::Rights::READ_WRITE | runtime::Rights::WAIT | runtime::Rights::TRANSFER,
                )
                .unwrap(),
        ),
        reserved,
        blocks: None,
        clock: Some(
            devmgr::rtc::Session::open(
                process::task(),
                service,
                device(devmgr::device::DriverKind::Rtc),
                until,
            )
            .unwrap(),
        ),
        entropy: devmgr::device::next(service, devmgr::device::DriverKind::Rng, 0, until)
            .unwrap()
            .map(|id| devmgr::rng::Session::open(process::task(), service, id, until).unwrap()),
        log: linux::Log::new(Some(
            kernel_log
                .try_clone(Rights::READ | Rights::TRANSFER)
                .unwrap(),
        )),
        ..Default::default()
    }
}
