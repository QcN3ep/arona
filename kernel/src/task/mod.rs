// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod handle;
mod lifecycle;
mod object;

pub(crate) use handle::HandleEntry;

pub use handle::{Handle, HandleError, HandleTable, PreparedTransfer, Rights, TransferRequest};
pub use lifecycle::allocated_task_records;
pub use lifecycle::allocated_task_resources;
pub use lifecycle::registered_tasks;
pub(crate) use lifecycle::{FastWindow, reclaim_finished, thread_exited};
pub use lifecycle::{Task, TaskError, TaskState};

pub use object::{Clock, Entropy, Object, ObjectReference, ObjectType, SystemInfo};
