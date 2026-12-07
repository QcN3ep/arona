// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use alloc::{vec, vec::Vec};
use fs::{FileSystem, ReadAt, archive::Archive};
use linux::elf::{Image, Machine};
use runtime::{
    Channel, DeviceSet, Handle, Rights, Task,
    ipc::{Message, Transfer},
    process::{self, ChildTask},
};

pub struct Service(Handle<Task>);

impl Service {
    pub fn wait(&self) {
        assert_eq!(self.0.wait(deadline()).unwrap(), 0);
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        self.0.terminate(0).unwrap();
        self.0.wait(deadline()).unwrap();
    }
}

pub fn launch(bytes: &[u8], machine: Machine, rights: Rights) -> (Service, Handle<Channel>) {
    let image = Image::parse(bytes, machine).unwrap();
    let mut child = ChildTask::new(process::task(), rights).unwrap();
    if image.entry >= runtime::restricted::SUPERVISOR_BASE as usize {
        child
            .restrict_bounds(
                runtime::restricted::SUPERVISOR_BASE as usize
                    ..runtime::restricted::SUPERVISOR_END as usize,
            )
            .unwrap();
    }
    for segment in image.segments {
        let range = segment.pages();
        let count = (range.len() / 4096) as u64;
        let mut frames = child
            .allocate(count, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)
            .unwrap();
        frames
            .write(segment.memory.start - range.start, segment.data)
            .unwrap();
        child
            .map(&frames, 0, count, Some(range.start), segment.permissions)
            .unwrap();
    }
    let (sender, receiver) = process::task()
        .channel(
            Rights::READ_WRITE | Rights::WAIT | Rights::DUPLICATE | Rights::TRANSFER,
            Rights::READ | Rights::WAIT | Rights::TRANSFER,
        )
        .unwrap();
    let task = child
        .start(
            image.entry,
            runtime::thread::DEFAULT_STACK_SIZE,
            Some((receiver, Rights::READ | Rights::WAIT)),
            process::clock().map(|clock| {
                clock
                    .try_clone(runtime::ObjectType::Clock.supported_rights())
                    .unwrap()
            }),
        )
        .unwrap();
    (Service(task), sender)
}

pub fn read(archive: &Archive, path: &str) -> Vec<u8> {
    let file = archive.open(path).unwrap();
    let mut bytes = vec![0; file.len()];
    file.read_exact_at(0, &mut bytes).unwrap();
    bytes
}

pub fn filesystem(
    archive: Archive,
    image: &[u8],
    machine: Machine,
) -> (Service, fs::Control<'static>, fs::Client<'static>) {
    let (service, channel) = launch(image, machine, fs::service::REQUIRED_RIGHTS);
    let (frames, length) = archive.into_parts().unwrap();
    let control = fs::Control::start(process::task(), channel, frames, length, deadline()).unwrap();
    let client = control.connect(deadline()).unwrap();
    (service, control, client)
}

pub fn devices(
    image: &[u8],
    machine: Machine,
    devices: &Handle<DeviceSet>,
) -> (Service, Handle<Channel>) {
    let rights = process::REQUIRED_RIGHTS
        | Rights::CREATE_EVENT
        | Rights::CREATE_PORT
        | Rights::CREATE_THREAD
        | Rights::CREATE_CHANNEL;
    let (service, channel) = launch(image, machine, rights);
    let rights = Rights::READ | Rights::RESOURCE_SPLIT;
    let mut request = Message::new(0, &[]).unwrap();
    request
        .push(Transfer {
            handle: devices.try_clone(rights | Rights::TRANSFER).unwrap().into(),
            rights,
        })
        .unwrap();
    assert_eq!(channel.call(&mut request, Some(deadline())).unwrap().tag, 0);
    (service, channel)
}

pub fn deadline() -> u64 {
    runtime::thread::now_ns().unwrap() + 30_000_000_000
}
