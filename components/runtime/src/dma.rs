// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! DMA domains, bus address mapping, and buffer access.

use crate::memory::{MappedPages, Permissions};
use crate::{BorrowedHandle, Device, DmaDomain, Error, FrameAllocation, Handle, Rights, Task};
pub use abi::dma::{DmaDirection, DmaState};
use abi::method::{device, dma, memory};

pub struct DmaMapping<'a> {
    range: DmaRange<'a>,
    frames: BorrowedHandle<'a, FrameAllocation>,
}

pub struct DmaBuffer<'a> {
    range: DmaRange<'a>,
    memory: MappedPages,
}

struct DmaRange<'a> {
    domain: BorrowedHandle<'a, DmaDomain>,
    address: Option<u64>,
    offset: u64,
    length: u64,
}

impl Handle<Device> {
    pub fn create_dma(&self, id: u32, rights: Rights) -> Result<Handle<DmaDomain>, Error> {
        // SAFETY: CREATE_DMA takes only handles and scalar values, with no local buffers.
        let [raw, _] = unsafe {
            self.borrow()
                .invoke(device::CREATE_DMA, [id as u64, rights.bits(), 0, 0, 0])
        }?;
        // SAFETY: A successful CREATE_DMA must deliver an exclusive new DMA domain handle.
        Ok(unsafe { Handle::from_raw(abi::Handle::from_raw(raw)) })
    }
}

impl Handle<DmaDomain> {
    pub fn state(&self) -> Result<DmaState, Error> {
        let [state, _] = self.borrow().query(abi::info::dma::STATE)?;
        DmaState::from_raw(state).ok_or(Error::Protocol)
    }

    pub fn map<'a>(
        &'a self,
        frames: &'a Handle<FrameAllocation>,
        first: u64,
        count: u64,
        direction: DmaDirection,
    ) -> Result<DmaMapping<'a>, Error> {
        Ok(DmaMapping {
            range: self.map_range(frames, first, count, direction)?,
            frames: frames.borrow(),
        })
    }

    pub fn allocate<'a>(
        &'a self,
        task: &Handle<Task>,
        count: u64,
        direction: DmaDirection,
    ) -> Result<DmaBuffer<'a>, Error> {
        let frames = task.allocate(count, Rights::READ_WRITE | Rights::DMA_MAP | Rights::MAP)?;
        self.buffer(frames, count, direction)
    }

    /// Allocate a physically contiguous DMA buffer aligned to a page boundary.
    /// The page count must be a power of two.
    pub fn allocate_contiguous<'a>(
        &'a self,
        task: &Handle<Task>,
        count: u64,
        direction: DmaDirection,
    ) -> Result<DmaBuffer<'a>, Error> {
        let frames = task.allocate_contiguous(
            count,
            4096,
            Rights::READ_WRITE | Rights::DMA_MAP | Rights::MAP,
        )?;
        self.buffer(frames, count, direction)
    }

    fn buffer(
        &self,
        frames: Handle<FrameAllocation>,
        count: u64,
        direction: DmaDirection,
    ) -> Result<DmaBuffer<'_>, Error> {
        let memory = MappedPages::map(&frames, 0, count, Permissions::ReadWrite)?;
        Ok(DmaBuffer {
            range: self.map_range(&frames, 0, count, direction)?,
            memory,
        })
    }

    fn map_range(
        &self,
        frames: &Handle<FrameAllocation>,
        first: u64,
        count: u64,
        direction: DmaDirection,
    ) -> Result<DmaRange<'_>, Error> {
        // SAFETY: MAP takes only handles and scalar values, with no local buffers.
        let [address, length] = unsafe {
            self.borrow().invoke(
                dma::MAP,
                [
                    frames.borrow().raw().raw(),
                    first,
                    count,
                    direction as u64,
                    0,
                ],
            )
        }?;
        Ok(DmaRange {
            domain: self.borrow(),
            address: Some(address),
            offset: first.checked_mul(4096).ok_or(Error::Protocol)?,
            length,
        })
    }

    pub fn resume(&self) -> Result<(), Error> {
        // SAFETY: RESUME takes only handles and scalar values, with no local buffers.
        unsafe { self.borrow().invoke(dma::RESUME, [0; 5]) }?;
        Ok(())
    }

    /// # Safety
    ///
    /// The device queue must be stopped, and in-flight DMA must have completed.
    pub fn quiesce(&self) -> Result<(), Error> {
        // SAFETY: QUIESCE takes only handles and scalar values, with no local buffers.
        unsafe { self.borrow().invoke(dma::QUIESCE, [0; 5]) }?;
        Ok(())
    }

    pub fn revoke(&self) -> Result<(), Error> {
        // SAFETY: REVOKE takes only handles and scalar values, with no local buffers.
        unsafe { self.borrow().invoke(dma::REVOKE, [0; 5]) }?;
        Ok(())
    }
}

impl DmaRange<'_> {
    fn bus_address(&self) -> Option<u64> {
        self.address
    }
    fn len(&self) -> u64 {
        self.length
    }
    fn is_empty(&self) -> bool {
        self.length == 0
    }

    fn read(
        &self,
        frames: BorrowedHandle<'_, FrameAllocation>,
        offset: u64,
        output: &mut [u8],
    ) -> Result<(), Error> {
        let offset = self.check(offset, output.len())?;
        synchronize();
        // SAFETY: The output buffer remains exclusively borrowed until the call returns.
        unsafe {
            frames.invoke(
                memory::READ,
                [
                    offset,
                    output.as_mut_ptr() as u64,
                    output.len() as u64,
                    0,
                    0,
                ],
            )
        }?;
        synchronize();
        Ok(())
    }

    fn write(
        &mut self,
        frames: BorrowedHandle<'_, FrameAllocation>,
        offset: u64,
        input: &[u8],
    ) -> Result<(), Error> {
        let offset = self.check(offset, input.len())?;
        synchronize();
        // SAFETY: The input buffer remains borrowed until the call returns.
        unsafe {
            frames.invoke(
                memory::WRITE,
                [offset, input.as_ptr() as u64, input.len() as u64, 0, 0],
            )
        }?;
        synchronize();
        Ok(())
    }

    fn unmap(&mut self) -> Result<(), Error> {
        if let Some(address) = self.address {
            // SAFETY: UNMAP takes only handles and scalar values, with no local buffers.
            unsafe { self.domain.invoke(dma::UNMAP, [address, 0, 0, 0, 0]) }?;
            self.address = None;
        }
        Ok(())
    }

    fn check(&self, offset: u64, length: usize) -> Result<u64, Error> {
        self.address.ok_or(Error::Kernel(abi::Error::Closed))?;
        if offset
            .checked_add(length as u64)
            .is_none_or(|end| end > self.length)
        {
            return Err(Error::Kernel(abi::Error::InvalidArgument));
        }
        self.offset.checked_add(offset).ok_or(Error::Protocol)
    }
}

macro_rules! buffer_access {
    ($ty:ident, $($access:tt)*) => {
        impl $ty<'_> {
            pub fn bus_address(&self) -> Option<u64> { self.range.bus_address() }
            pub fn len(&self) -> u64 { self.range.len() }
            pub fn is_empty(&self) -> bool { self.range.is_empty() }
            pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
                self.range.read(self.frames $($access)*, offset, output)
            }
            pub fn write(&mut self, offset: u64, input: &[u8]) -> Result<(), Error> {
                self.range.write(self.frames $($access)*, offset, input)
            }
            pub fn unmap(&mut self) -> Result<(), Error> { self.range.unmap() }
        }
    };
}
buffer_access!(DmaMapping,);

impl DmaBuffer<'_> {
    pub fn bus_address(&self) -> Option<u64> {
        self.range.bus_address()
    }
    pub fn len(&self) -> u64 {
        self.range.len()
    }
    pub fn is_empty(&self) -> bool {
        self.range.is_empty()
    }

    pub fn read(&self, offset: u64, output: &mut [u8]) -> Result<(), Error> {
        let offset = usize::try_from(self.range.check(offset, output.len())?)
            .map_err(|_| Error::Kernel(abi::Error::InvalidArgument))?;
        synchronize();
        self.memory.read(offset, output)?;
        synchronize();
        Ok(())
    }

    pub fn read_to_mapped(
        &self,
        offset: u64,
        output: &MappedPages,
        output_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        let offset = usize::try_from(self.range.check(offset, length)?)
            .map_err(|_| Error::Kernel(abi::Error::InvalidArgument))?;
        synchronize();
        self.memory.copy_to(offset, output, output_offset, length)?;
        Ok(())
    }

    pub fn write(&mut self, offset: u64, input: &[u8]) -> Result<(), Error> {
        let offset = usize::try_from(self.range.check(offset, input.len())?)
            .map_err(|_| Error::Kernel(abi::Error::InvalidArgument))?;
        synchronize();
        self.memory.write(offset, input)?;
        synchronize();
        Ok(())
    }

    pub fn write_from_mapped(
        &mut self,
        offset: u64,
        input: &MappedPages,
        input_offset: usize,
        length: usize,
    ) -> Result<(), Error> {
        let offset = usize::try_from(self.range.check(offset, length)?)
            .map_err(|_| Error::Kernel(abi::Error::InvalidArgument))?;
        input.copy_to(input_offset, &self.memory, offset, length)?;
        synchronize();
        Ok(())
    }

    pub fn unmap(&mut self) -> Result<(), Error> {
        self.range.unmap()?;
        self.memory.unmap()
    }
}

pub fn synchronize() {
    #[cfg(target_arch = "riscv64")]
    // SAFETY: The barrier must not modify the stack or general-purpose registers.
    unsafe {
        core::arch::asm!("fence iorw, iorw", options(nostack, preserves_flags));
    }
    #[cfg(target_arch = "loongarch64")]
    // SAFETY: The barrier must not modify the stack or general-purpose registers.
    unsafe {
        core::arch::asm!("dbar 0", options(nostack, preserves_flags));
    }
}

impl Drop for DmaRange<'_> {
    fn drop(&mut self) {
        // An active domain refuses unmapping; the domain retains the page frames.
        let _ = self.unmap();
    }
}
