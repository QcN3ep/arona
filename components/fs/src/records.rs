// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Owner-scoped shared status and completion records with retained grant isolation.

use crate::Error;
use alloc::{
    rc::{Rc, Weak},
    vec::Vec,
};
use core::cell::{Cell, RefCell};
use runtime::{FrameAllocation, Handle, Rights, memory::AtomicPageWriter};

pub(crate) const STATUS_WORDS: usize = 32;
pub(crate) const COMPLETION_WORDS: usize = 8;

#[derive(Default)]
pub struct RecordPool(Rc<RefCell<[Vec<Rc<Page>>; 3]>>);

pub struct RecordGrant {
    pub frames: Handle<FrameAllocation>,
    pub offset: usize,
}

struct Page {
    writer: AtomicPageWriter,
    frames: Handle<FrameAllocation>,
    allocated: Cell<u64>,
    live: Cell<u64>,
}

pub(crate) struct Record {
    owner: Weak<RefCell<[Vec<Rc<Page>>; 3]>>,
    page: Rc<Page>,
    offset: usize,
    kind: usize,
}

impl RecordPool {
    pub(crate) fn contains(&self, records: &[Record], kind: usize) -> bool {
        records
            .iter()
            .any(|record| record.owner.ptr_eq(&Rc::downgrade(&self.0)) && record.kind == kind)
    }

    pub(crate) fn record<'a>(
        &self,
        records: &'a mut Vec<Record>,
        kind: usize,
    ) -> Result<(&'a Record, bool), Error> {
        records.retain(|record| {
            record.owner.strong_count() != 0 || record.page.in_use().unwrap_or(true)
        });
        if let Some(index) = records
            .iter()
            .position(|record| record.owner.ptr_eq(&Rc::downgrade(&self.0)) && record.kind == kind)
        {
            return Ok((&records[index], false));
        }
        records.try_reserve(1).map_err(|_| Error::NoSpace)?;
        let words = if kind == 0 {
            STATUS_WORDS
        } else {
            COMPLETION_WORDS
        };
        let slots = u64::MAX >> (64 - 512 / words);
        let mut pools = self.0.borrow_mut();
        let pages = &mut pools[kind];
        let mut available = None;
        for page in pages.iter() {
            let mut used = page.allocated.get();
            // An old mapping or in-flight capability retains authority over every retired slot.
            if used == slots && !page.in_use()? {
                used = page.live.get();
                page.allocated.set(used);
            }
            if used != slots {
                available = Some(Rc::clone(page));
                break;
            }
        }
        let page = match available {
            Some(page) => page,
            None => {
                pages.try_reserve(1).map_err(|_| Error::NoSpace)?;
                let (writer, frames) = AtomicPageWriter::new()?;
                let page = Rc::new(Page {
                    writer,
                    frames,
                    allocated: Cell::new(0),
                    live: Cell::new(0),
                });
                pages.push(Rc::clone(&page));
                page
            }
        };
        let slot = (!page.allocated.get() & slots).trailing_zeros() as usize;
        page.allocated.set(page.allocated.get() | (1 << slot));
        page.live.set(page.live.get() | (1 << slot));
        records.push(Record {
            owner: Rc::downgrade(&self.0),
            page,
            offset: slot * words,
            kind,
        });
        let record = records.last().unwrap();
        for index in 0..words {
            record.store_u64(index, 0);
        }
        Ok((record, true))
    }
}

impl Page {
    fn in_use(&self) -> Result<bool, Error> {
        let state = self.frames.state()?;
        Ok(state.handle_owners > 1 || state.mappings > 1)
    }
}

impl Record {
    pub(crate) fn grant(&self) -> Result<RecordGrant, Error> {
        let rights = (if self.kind == 2 {
            Rights::READ_WRITE
        } else {
            Rights::READ
        }) | Rights::MAP
            | Rights::TRANSFER;
        Ok(RecordGrant {
            frames: self.page.frames.try_clone(rights)?,
            offset: self.offset,
        })
    }

    pub(crate) fn load_u64(&self, index: usize) -> Option<u64> {
        self.page.writer.load_u64(self.offset + index)
    }

    pub(crate) fn store_u64(&self, index: usize, value: u64) -> bool {
        self.page.writer.store_u64(self.offset + index, value)
    }

    pub(crate) fn compare_exchange_u64(
        &self,
        index: usize,
        expected: u64,
        value: u64,
    ) -> Option<u64> {
        self.page
            .writer
            .compare_exchange_u64(self.offset + index, expected, value)
    }
}

impl Drop for Record {
    fn drop(&mut self) {
        let words = if self.kind == 0 {
            STATUS_WORDS
        } else {
            COMPLETION_WORDS
        };
        self.page
            .live
            .set(self.page.live.get() & !(1 << (self.offset / words)));
    }
}
