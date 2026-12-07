// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use super::error::CallError;
use crate::task::{Object, Task};
use abi::{Handle, Rights};

pub(super) fn create<const N: usize>(
    caller: &Task,
    rights: [Rights; N],
    build: impl FnOnce() -> Result<[Object; N], CallError>,
) -> Result<[Handle; N], CallError> {
    caller.create_handles(rights, build)
}
