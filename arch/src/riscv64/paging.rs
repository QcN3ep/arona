// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

use core::arch::asm;
use core::ops::Range;

use kernel::hardware::mmu::{
    MemoryType, MmuError, PageAttributes, PageMapping, PagePermissions, TlbTag,
};

use kernel::memory::Frame;

use crate::paging::{self, AsidState, Format, TlbFlush};

// REFERENCE: https://docs.riscv.org/reference/isa/priv/supervisor.html
const VALID: u64 = 1;
const READ: u64 = 1 << 1;
const WRITE: u64 = 1 << 2;
const EXECUTE: u64 = 1 << 3;
const USER: u64 = 1 << 4;
const GLOBAL: u64 = 1 << 5;
const ACCESSED: u64 = 1 << 6;
const DIRTY: u64 = 1 << 7;
// Dirty marks an invalid leaf that retains its backing page frames. A non-leaf
// entry must keep dirty clear, and hardware ignores dirty while valid is clear, so
// a set dirty bit cannot be mistaken for a table entry above the base level; the
// RSW bits remain available for software-defined metadata.
const NO_ACCESS: u64 = 1 << 7;
const PPN: u64 = ((1 << 44) - 1) << 10;

fn invalidate_address(address: usize) {
    // SAFETY: address must be a canonical virtual address in the current address space.
    unsafe { asm!("sfence.vma {address}, zero", address = in(reg) address, options(nostack)) };
}

crate::declare_hardware!(
    static MMU: paging::MmuBackend<Sv39> = paging::MmuBackend(Sv39) => kernel::hardware::mmu::bind
);

pub struct Sv39;

// Like trap entry state, this belongs to the boot processor; secondary CPUs are not started.
static mut ASIDS: AsidState = AsidState::new();

impl Format for Sv39 {
    const LEVELS: usize = 3;
    const VIRTUAL_BITS: u32 = 39;
    const DEVICE_MEMORY_TYPE: MemoryType = MemoryType::Normal;
    const PHYSICAL_BITS: u32 = 56;

    fn encode_table(&self, address: u64) -> u64 {
        (address >> 2) | VALID
    }

    fn decode_table(&self, entry: u64) -> Result<u64, MmuError> {
        if entry & !PPN != VALID {
            return Err(MmuError::InvalidTable);
        }
        Ok((entry & PPN) << 2)
    }

    fn encode_mapping(&self, mapping: PageMapping, level: usize) -> Result<u64, MmuError> {
        let attributes = mapping.attributes;
        if attributes.global
            && (attributes.user_accessible || attributes.permissions == PagePermissions::NoAccess)
        {
            return Err(MmuError::InvalidAttributes);
        }
        let permissions = match attributes.permissions {
            PagePermissions::NoAccess => NO_ACCESS,
            PagePermissions::ReadOnly => READ,
            PagePermissions::ReadWrite => READ | WRITE | DIRTY,
            PagePermissions::ReadExecute => READ | EXECUTE,
            PagePermissions::ReadWriteExecute => READ | WRITE | EXECUTE | DIRTY,
            PagePermissions::ExecuteOnly => EXECUTE,
        };
        if attributes.memory_type == MemoryType::Device {
            return Err(if permissions & EXECUTE != 0 {
                MmuError::InvalidAttributes
            } else {
                MmuError::Unsupported
            });
        }
        if level > 1 {
            return Err(MmuError::Unsupported);
        }
        Ok((mapping.physical_address >> 2)
            | if attributes.permissions == PagePermissions::NoAccess {
                0
            } else {
                VALID | ACCESSED
            }
            | permissions
            | if attributes.user_accessible { USER } else { 0 }
            | if attributes.global { GLOBAL } else { 0 })
    }

    fn decode_mapping(&self, entry: u64, level: usize) -> Result<PageMapping, MmuError> {
        if level > 1 {
            return Err(MmuError::InvalidTable);
        }
        let no_access = entry & !(PPN | USER | GLOBAL) == NO_ACCESS;
        let global = entry & GLOBAL != 0;
        if !no_access
            && (entry & VALID == 0
                || entry
                    & !(PPN | VALID | READ | WRITE | EXECUTE | USER | GLOBAL | ACCESSED | DIRTY)
                    != 0)
        {
            return Err(MmuError::InvalidTable);
        }
        if global && (entry & USER != 0 || no_access) {
            return Err(MmuError::InvalidAttributes);
        }
        let permissions = if no_access {
            PagePermissions::NoAccess
        } else {
            match entry & (READ | WRITE | EXECUTE) {
                READ => PagePermissions::ReadOnly,
                flags if flags == READ | WRITE => PagePermissions::ReadWrite,
                flags if flags == READ | EXECUTE => PagePermissions::ReadExecute,
                flags if flags == READ | WRITE | EXECUTE => PagePermissions::ReadWriteExecute,
                EXECUTE => PagePermissions::ExecuteOnly,
                _ => return Err(MmuError::InvalidAttributes),
            }
        };
        Ok(PageMapping {
            physical_address: (entry & PPN) << 2,
            attributes: PageAttributes {
                permissions,
                memory_type: MemoryType::Normal,
                user_accessible: entry & USER != 0,
                global,
            },
        })
    }

    fn is_mapping(entry: u64, level: usize) -> bool {
        level == 0 || entry & (READ | WRITE | EXECUTE | NO_ACCESS) != 0
    }

    fn invalidate_address(&self, address: usize, tag: Option<&TlbTag>) {
        let Some(tag) = tag else {
            invalidate_address(address);
            return;
        };
        let _access = paging::lock_memory();
        // SAFETY: The memory lock serializes ASID state, and local interrupts are disabled.
        let state = unsafe { &*core::ptr::addr_of!(ASIDS) };
        if state.max_asid == 0 {
            invalidate_address(address);
        } else if let Some(asid) = state.current(tag) {
            // SAFETY: The address is canonical and the ASID belongs to this generation.
            unsafe {
                asm!("sfence.vma {address}, {asid}", address = in(reg) address,
                    asid = in(reg) usize::from(asid), options(nostack));
            }
        }
    }

    fn invalidate_address_space(&self, tag: Option<&TlbTag>) {
        let Some(tag) = tag else {
            self.invalidate_all();
            return;
        };
        let _access = paging::lock_memory();
        // SAFETY: The memory lock serializes ASID state, and local interrupts are disabled.
        let state = unsafe { &*core::ptr::addr_of!(ASIDS) };
        if state.max_asid == 0 {
            self.invalidate_all();
        } else if let Some(asid) = state.current(tag) {
            // SAFETY: This ASID belongs to the current local allocation generation.
            unsafe {
                asm!("sfence.vma zero, {asid}", asid = in(reg) usize::from(asid), options(nostack));
            };
        }
    }

    fn switch_root(&self, root: Frame, tag: Option<&TlbTag>) -> Result<(), MmuError> {
        paging::validate_physical::<Self>(root.address())?;
        let _access = paging::lock_memory();
        // SAFETY: Only the boot processor runs, with interrupts disabled and the memory lock held.
        let state = unsafe { &mut *core::ptr::addr_of_mut!(ASIDS) };
        let first = !state.initialized;
        if first {
            state.max_asid = probe_asids(root);
            state.initialized = true;
        }
        let (asid, flush) = state.assign(tag);
        let satp = (8usize << 60) | (usize::from(asid) << 44) | (root.address() as usize >> 12);
        // SAFETY: The retained root covers current code, stack, data, and window; interrupts are disabled.
        unsafe {
            if !first && matches!(flush, TlbFlush::AddressSpace) && asid != 0 {
                asm!("sfence.vma zero, {asid}", asid = in(reg) usize::from(asid), options(nostack));
            }
            asm!("csrw satp, {satp}", satp = in(reg) satp, options(nostack));
            if first || matches!(flush, TlbFlush::All | TlbFlush::NonGlobal) {
                asm!("sfence.vma", options(nostack));
            } else if matches!(flush, TlbFlush::AddressSpace) && asid == 0 {
                // A literal zero operand includes globals when entering an untagged root.
                asm!("sfence.vma zero, zero", options(nostack));
            }
        }
        Ok(())
    }

    fn invalidate_all(&self) {
        // SAFETY: The processor must allow executing the S-mode address translation synchronization instruction.
        unsafe { asm!("sfence.vma", options(nostack)) };
    }

    fn synchronize_code(&self, range: Range<usize>) -> Result<(), MmuError> {
        paging::validate_code_range(&range, 39)?;
        if !range.is_empty() {
            // SAFETY: The range must be a valid normal memory mapping, and prior writes must have completed.
            unsafe { asm!("fence.i", options(nostack)) };
        }
        Ok(())
    }

    fn synchronize_frame(&self, frame: Frame) -> Result<(), MmuError> {
        paging::validate_physical::<Self>(frame.address())?;
        // SAFETY: Prior page frame writes must have completed, and the processor must allow executing the instruction cache synchronization.
        unsafe { asm!("fence.i", options(nostack)) };
        Ok(())
    }
}

fn probe_asids(root: Frame) -> u16 {
    let current: usize;
    let probed: usize;
    // SAFETY: The first switch holds the memory lock with interrupts disabled; the current Sv39 root or boot target remains valid while probing.
    unsafe {
        asm!("csrr {current}, satp", current = out(reg) current, options(nostack));
        let ppn = if current >> 60 == 8 {
            current & ((1usize << 44) - 1)
        } else {
            root.address() as usize >> 12
        };
        let probe = (8usize << 60) | (0xffffusize << 44) | ppn;
        asm!("csrw satp, {probe}", "csrr {probed}, satp",
            probe = in(reg) probe, probed = out(reg) probed, options(nostack));
    }
    ((probed >> 44) & 0xffff) as u16
}
