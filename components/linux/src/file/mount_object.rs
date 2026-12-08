// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Open descriptions for Linux filesystem contexts and detached mount references.

use alloc::{rc::Rc, vec::Vec};
use core::cell::{Cell, RefCell};

pub(crate) struct MountObject<'a> {
    pub flags: Cell<u32>,
    pub state: RefCell<State<'a>>,
}

pub(crate) enum State<'a> {
    Parameters(Parameters),
    Creating,
    Picked(Picked<'a>),
    PickFailed {
        _directory: fs::Directory<'a>,
    },
    Reconfiguring,
    Prepared {
        volume: Rc<fs::DetachedMount<'a>>,
        read_only: bool,
        block: bool,
    },
    Consumed,
    Failed,
    Mount {
        volume: Rc<fs::DetachedMount<'a>>,
        read_only: bool,
        no_symlink_follow: bool,
    },
}

pub(crate) struct Picked<'a> {
    pub directory: fs::Directory<'a>,
    pub capacity: Option<usize>,
    pub read_only: Option<bool>,
}

pub(crate) struct Parameters {
    pub block_type: Option<fs::BlockFsType>,
    pub capacity: usize,
    pub mode: u16,
    pub uid: u32,
    pub gid: u32,
    pub source: Vec<u8>,
    pub read_only: Option<bool>,
}

impl MountObject<'_> {
    pub fn new(flags: u32, state: State<'_>) -> MountObject<'_> {
        MountObject {
            flags: Cell::new(flags),
            state: RefCell::new(state),
        }
    }
}
