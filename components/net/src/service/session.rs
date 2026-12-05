// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::{
    operation::{Command, Output},
    respond,
};
use crate::{Error, Readiness, protocol as p};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use net::{AddressFamily, Endpoint, SocketInfo, SocketKind, SocketState};
use runtime::{
    Channel, Event, Handle, Reply, Rights,
    ipc::{self, Message, ReceivedMessage, WaitItem, WaitMode},
    process,
};

pub(super) struct Session {
    pub channel: Handle<Channel>,
    pub kind: Option<SocketKind>,
    pub socket: Option<lwip::Socket>,
    observer: Option<lwip::Subscription>,
    work: Option<Work>,
    retired: u64,
    watchers: Vec<Watcher>,
    pub(super) listening: bool,
    inode: u64,
    pub(super) uid: u32,
}

static NEXT_INODE: AtomicU64 = AtomicU64::new(1);
struct Watcher {
    channel: Handle<Channel>,
    event: Handle<Event>,
    seen: Readiness,
    wait: Option<(u64, Handle<Reply>)>,
}

impl Watcher {
    fn request(
        &mut self,
        request: &ReceivedMessage,
        reply: Handle<Reply>,
        state: Readiness,
    ) -> Result<(), Error> {
        match (request.tag, request.words(), request.handles()) {
            (p::SNAPSHOT, [], []) => reply_readiness(&reply, state),
            (p::WAIT_READINESS, [sequence], []) => {
                if let Some((_, previous)) = self.wait.replace((*sequence, reply)) {
                    respond(&previous, super::code(Error::Canceled), &[])?;
                }
                Ok(())
            }
            _ => respond(&reply, super::code(Error::InvalidRequest), &[]),
        }
    }

    fn publish(&mut self, state: Readiness) -> Result<(), Error> {
        if self.seen != state {
            self.event.signal(1)?;
            self.seen = state;
        }
        if self
            .wait
            .as_ref()
            .is_some_and(|(sequence, _)| *sequence != state.sequence)
        {
            let (_, reply) = self.wait.take().unwrap();
            reply_readiness(&reply, state)?;
        }
        Ok(())
    }
}

fn reply_readiness(reply: &Handle<Reply>, state: Readiness) -> Result<(), Error> {
    respond(reply, 0, &[state.sequence, super::flags(state)])
}

struct Work {
    id: u64,
    stage: Stage,
    reply: Option<Handle<Reply>>,
    defer: bool,
}
enum Stage {
    Queued(Command),
    Shutdown(lwip::PendingShutdown),
    Close(lwip::PendingClose),
    Done(Result<Output, Error>),
}

impl Session {
    pub(super) fn new(channel: Handle<Channel>) -> Self {
        Self {
            channel,
            kind: None,
            socket: None,
            observer: None,
            work: None,
            retired: 0,
            watchers: Vec::new(),
            listening: false,
            inode: 0,
            uid: 0,
        }
    }
    pub(super) fn install(&mut self, socket: lwip::Socket, observer: lwip::Subscription) {
        self.kind = Some(match socket.kind() {
            lwip::SocketKind::Tcp => SocketKind::Tcp,
            lwip::SocketKind::Udp => SocketKind::Udp,
        });
        self.socket = Some(socket);
        self.observer = Some(observer);
        self.listening = false;
        self.inode = NEXT_INODE.fetch_add(1, Ordering::Relaxed);
    }
    /// Snapshot one live socket for `/proc/net`; sockets being torn down are skipped.
    pub(super) fn info(&mut self) -> Option<SocketInfo> {
        let socket = self.socket.as_mut()?;
        let kind = self.kind?;
        let family = match socket.family() {
            lwip::AddressFamily::Ipv4 => AddressFamily::Ipv4,
            lwip::AddressFamily::Ipv6 => AddressFamily::Ipv6,
        };
        let local = socket.local_endpoint().ok()?;
        let local = Endpoint {
            address: local.address,
            port: local.port,
        };
        let peer = socket.peer_endpoint().ok().map(|endpoint| Endpoint {
            address: endpoint.address,
            port: endpoint.port,
        });
        let state = match (kind, self.listening, peer.is_some(), local.port) {
            (SocketKind::Tcp, true, _, _) => SocketState::Listen,
            (_, _, true, _) => SocketState::Established,
            (SocketKind::Udp, false, false, port) if port != 0 => SocketState::Unconnected,
            _ => SocketState::Close,
        };
        Some(SocketInfo {
            kind,
            family,
            local,
            peer,
            state,
            inode: self.inode,
            uid: self.uid,
        })
    }
    pub(super) fn queued(&self) -> bool {
        self.work
            .as_ref()
            .is_some_and(|work| matches!(work.stage, Stage::Queued(_)))
    }
    fn snapshot(&self) -> Readiness {
        self.observer
            .as_ref()
            .map_or_else(Readiness::default, |observer| {
                let state = observer.snapshot();
                Readiness {
                    sequence: state.sequence,
                    readable: state.readable,
                    writable: state.writable,
                    error: state.error,
                    read_closed: state.read_closed,
                    write_closed: state.write_closed,
                    closed: state.closed,
                }
            })
    }
    pub(super) fn poll(&mut self) -> Result<bool, Error> {
        match self.channel.receive(WaitMode::Poll) {
            Ok(mut request) => {
                if let Some(reply) = request.take_reply() {
                    let mut reply = Some(reply);
                    if let Err(error) = self.request(&mut request, &mut reply)
                        && let Some(reply) = reply
                    {
                        let _ = respond(&reply, super::code(error), &[]);
                    }
                }
            }
            Err(runtime::Error::Kernel(runtime::KernelError::EndOfStream)) => return Ok(false),
            Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {}
            Err(error) => return Err(error.into()),
        }
        let state = self.snapshot();
        let mut index = 0;
        while index < self.watchers.len() {
            let watcher = &mut self.watchers[index];
            match watcher.channel.receive(WaitMode::Poll) {
                Ok(mut request) => {
                    if let Some(reply) = request.take_reply() {
                        watcher.request(&request, reply, state)?;
                    }
                }
                Err(runtime::Error::Kernel(runtime::KernelError::EndOfStream)) => {
                    self.watchers.swap_remove(index);
                    continue;
                }
                Err(runtime::Error::Kernel(runtime::KernelError::WouldBlock)) => {}
                Err(error) => return Err(error.into()),
            }
            watcher.publish(state)?;
            index += 1;
        }
        Ok(true)
    }
    fn request(
        &mut self,
        request: &mut ReceivedMessage,
        pending_reply: &mut Option<Handle<Reply>>,
    ) -> Result<(), Error> {
        let reply = pending_reply.as_ref().unwrap();
        if matches!(request.tag, p::SUBMIT | p::SUBMIT_RESULT) {
            return self.submit(request, pending_reply);
        }
        if request.tag == p::SUBSCRIBE {
            return self.subscribe(request, reply);
        }
        if !request.handles().is_empty() {
            return Err(Error::InvalidRequest);
        }
        if request.tag == p::SNAPSHOT && request.words().is_empty() {
            let state = self.snapshot();
            return respond(reply, 0, &[state.sequence, super::flags(state)]);
        }
        let [id] = *request.words() else {
            return Err(Error::InvalidRequest);
        };
        if request.tag == p::ACK && id != 0 && id <= self.retired {
            return respond(reply, 0, &[]);
        }
        let work = self
            .work
            .as_mut()
            .filter(|work| work.id == id)
            .ok_or(Error::InvalidRequest)?;
        match request.tag {
            p::RESULT => {
                if let Stage::Done(result) = &mut work.stage {
                    Output::respond(result, reply)
                } else {
                    work.reply = pending_reply.take();
                    Ok(())
                }
            }
            p::CANCEL => {
                let status = match work.stage {
                    Stage::Queued(_) => {
                        work.stage = Stage::Done(Err(Error::Canceled));
                        0
                    }
                    Stage::Done(_) => 1,
                    Stage::Shutdown(_) | Stage::Close(_) => 2,
                };
                respond(reply, 0, &[status])
            }
            p::ACK if matches!(work.stage, Stage::Done(_)) => {
                self.retired = id;
                self.work = None;
                respond(reply, 0, &[])
            }
            p::ACK => Err(Error::Busy),
            _ => Err(Error::InvalidRequest),
        }
    }
    fn submit(
        &mut self,
        request: &mut ReceivedMessage,
        pending_reply: &mut Option<Handle<Reply>>,
    ) -> Result<(), Error> {
        let Some(&id) = request.words().first() else {
            return Err(Error::InvalidRequest);
        };
        if id == 0 || id <= self.retired {
            return Err(Error::InvalidRequest);
        }
        let with_result = request.tag == p::SUBMIT_RESULT;
        if let Some(work) = &mut self.work {
            if work.id != id {
                return Err(Error::Busy);
            }
            let reply = pending_reply.as_ref().unwrap();
            return match &mut work.stage {
                Stage::Done(result) if with_result => Output::respond(result, reply),
                _ => respond(reply, 0, &[]),
            };
        }
        let stage = match Command::decode(
            request,
            self.kind,
            self.socket.as_ref().map(lwip::Socket::family),
        ) {
            Ok(command) => Stage::Queued(command),
            Err(error) => Stage::Done(Err(error)),
        };
        self.work = Some(Work {
            id,
            stage,
            reply: with_result.then(|| pending_reply.take().unwrap()),
            defer: true,
        });
        if let Some(reply) = pending_reply {
            respond(reply, 0, &[])?;
        }
        Ok(())
    }
    fn subscribe(
        &mut self,
        request: &mut ReceivedMessage,
        reply: &Handle<Reply>,
    ) -> Result<(), Error> {
        if !request.words().is_empty() || request.handles().len() != 1 {
            return Err(Error::InvalidRequest);
        }
        let channel = p::take(request, p::CHANNEL)?;
        self.watchers.try_reserve(1).map_err(|_| Error::NoMemory)?;
        let event = process::task()
            .event(Rights::WAIT | Rights::SIGNAL | Rights::DUPLICATE | Rights::TRANSFER)?;
        let state = self.snapshot();
        let mut response = Message::new(0, &[state.sequence, super::flags(state)])?;
        p::push(
            &mut response,
            event.try_clone(Rights::WAIT | Rights::TRANSFER)?,
            Rights::WAIT,
        )?;
        reply.send(&mut response)?;
        self.watchers.push(Watcher {
            channel,
            event,
            seen: state,
            wait: None,
        });
        Ok(())
    }
    pub(super) fn progress(
        &mut self,
        stack: &lwip::Stack,
        reserve: Result<(), Error>,
    ) -> Result<Option<Session>, Error> {
        let Some(mut work) = self.work.take() else {
            return Ok(None);
        };
        let mut child = None;
        work.stage = match work.stage {
            Stage::Queued(command) if work.defer => {
                work.defer = false;
                Stage::Queued(command)
            }
            Stage::Queued(Command::Shutdown(direction)) => match self.socket.take() {
                Some(socket) => Stage::Shutdown(socket.shutdown(direction)),
                None => Stage::Done(Err(Error::Closed)),
            },
            Stage::Queued(Command::Close) => match self.socket.take() {
                Some(socket) => Stage::Close(socket.close()),
                None => Stage::Done(Err(Error::Closed)),
            },
            Stage::Queued(command) => Stage::Done(command.execute(self, stack, reserve).map(
                |(output, accepted)| {
                    child = accepted;
                    output
                },
            )),
            Stage::Shutdown(mut operation) => match operation.try_complete() {
                Some((socket, result)) => {
                    self.socket = Some(socket);
                    Stage::Done(result.map(|()| Output::done()).map_err(super::error))
                }
                None => Stage::Shutdown(operation),
            },
            Stage::Close(operation) if operation.is_complete() => Stage::Done(Ok(Output::done())),
            stage => stage,
        };
        if let Stage::Done(result) = &mut work.stage
            && let Some(reply) = work.reply.take()
        {
            let _ = Output::respond(result, &reply);
        }
        self.work = Some(work);
        Ok(child)
    }
    pub(super) fn wait_count(&self) -> usize {
        3 + self.watchers.len()
    }
    pub(super) fn wait_items<'a>(&'a self, waits: &mut Vec<WaitItem<'a>>) {
        waits.push(WaitItem::new(
            &self.channel,
            ipc::READABLE | ipc::PEER_CLOSED,
        ));
        if let Some(observer) = &self.observer {
            waits.push(WaitItem::new(observer.event(), 1));
        }
        if let Some(work) = &self.work {
            match &work.stage {
                Stage::Shutdown(operation) => {
                    if let Some(event) = operation.event() {
                        waits.push(WaitItem::new(event, 1));
                    }
                }
                Stage::Close(operation) => waits.push(WaitItem::new(operation.event(), 1)),
                _ => {}
            }
        }
        for watcher in &self.watchers {
            waits.push(WaitItem::new(
                &watcher.channel,
                ipc::READABLE | ipc::PEER_CLOSED,
            ));
        }
    }
}
