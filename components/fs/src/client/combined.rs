// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Native resolution followed by an operation without another path traversal request.

use super::{
    Client, Directory, OpenedNode, Pending, ResolveState, path, request::encode_path_request,
    scratch::ScratchPool,
};
use crate::{Error, OpenOptions, ResolveOptions, ResolveOutcome, protocol};
use alloc::{rc::Rc, vec, vec::Vec};
use runtime::{Handle, Rights, Task, ipc::ReceivedMessage};

#[derive(Clone, Copy)]
pub enum ResolveAction {
    Open {
        options: OpenOptions,
        directory: bool,
    },
    Unlink {
        directory: bool,
        trailing: bool,
    },
}

pub struct ResolvedOperation<'a> {
    pub outcome: ResolveOutcome,
    pub opened: Option<OpenedNode<'a>>,
    pub removed: bool,
}

pub struct OperationState<'a> {
    task: &'a Handle<Task>,
    channel: Option<Rc<super::FileConnection>>,
    owner: alloc::sync::Arc<()>,
    scratch: Rc<ScratchPool>,
    resolve: ResolveState,
}

pub type PendingResolvedOperation<'a> = Pending<ResolvedOperation<'a>, OperationState<'a>>;

impl<'a> Client<'a> {
    pub fn start_resolved_operation(
        &self,
        directory: Option<&Directory<'_>>,
        path: &[u8],
        options: ResolveOptions,
        action: ResolveAction,
    ) -> Result<PendingResolvedOperation<'a>, Error> {
        path::check_path(path)?;
        let (kind, arguments, channel) = match action {
            ResolveAction::Open { options, directory } => {
                options.validate()?;
                let [flags, permissions] = options.encode();
                (
                    1,
                    vec![flags | (u64::from(directory) << 8), permissions],
                    Some(self.file_connection()?),
                )
            }
            ResolveAction::Unlink {
                directory,
                trailing,
            } => (
                2,
                vec![u64::from(directory) | (u64::from(trailing) << 1)],
                None,
            ),
        };
        let flags = options.encode()? | (1 << 16) | (kind << 24);
        let mut header = vec![
            protocol::RESOLVE | (flags << 8),
            self.anchor_id(directory)?,
            path.len() as u64,
        ];
        header.extend(arguments);
        let (mut request, hold) =
            encode_path_request(&self.scratch, self.task, protocol::RELATIVE, &header, path)?;
        let (output, handle) = self.scratch.output(self.task, super::PAGE_SIZE)?;
        protocol::transfer(&mut request, handle, Rights::WRITE)?;
        if let Some(channel) = &channel {
            channel.address(&mut request);
        }
        Ok(Pending::new(
            self.channel.start_call(&mut request)?,
            OperationState {
                task: self.task,
                channel,
                owner: alloc::sync::Arc::clone(&self.identity),
                scratch: Rc::clone(&self.scratch),
                resolve: ResolveState {
                    canonical: None,
                    hold,
                    output: Some(output),
                },
            },
            complete,
        ))
    }
}

fn complete<'a>(
    state: OperationState<'a>,
    response: ReceivedMessage,
) -> Result<ResolvedOperation<'a>, Error> {
    let response = protocol::response_status(response)?;
    let open = response.words().last() == Some(&4)
        && (response.words().len() >= 5 || matches!(response.words(), [0, _, _, 4]))
        && state.channel.is_some();
    let removed = matches!(response.words(), [5, _]);
    if !open && !removed {
        return Ok(ResolvedOperation {
            outcome: path::complete_resolve(state.resolve, response)?,
            opened: None,
            removed: false,
        });
    }
    let length = if open {
        response.words()[response.words().len() - 2]
    } else {
        response.words()[1]
    } as usize;
    if length == 0 || length >= super::PAGE_SIZE {
        return Err(Error::InvalidData);
    }
    let output = state.resolve.output.ok_or(Error::InvalidData)?;
    let mut path = Vec::new();
    path.try_reserve_exact(length).map_err(|_| Error::NoSpace)?;
    path.resize(length, 0);
    output.read(0, &mut path)?;
    output.recycle();
    let opened = if open {
        Some(path::complete_node(
            (
                state.task,
                state.channel.ok_or(Error::InvalidData)?,
                state.owner,
                state.scratch,
                state.resolve.hold,
            ),
            response,
        )?)
    } else {
        state.resolve.hold.recycle();
        None
    };
    Ok(ResolvedOperation {
        outcome: ResolveOutcome::Complete { path, info: None },
        opened,
        removed,
    })
}
