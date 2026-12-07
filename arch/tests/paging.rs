// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#![no_std]
#![no_main]
#![feature(custom_test_frameworks)]
#![test_runner(support::run)]
#![reexport_test_harness_main = "test_main"]

mod support;

#[path = "device/uart.rs"]
mod uart_tests;

use core::sync::atomic::{AtomicUsize, Ordering};

use arch::mmio::Uart;
use kernel::{
    hardware::mmu::{
        MemoryType, Mmu, MmuError, PAGE_SIZE, PageAttributes, PageMapping, PagePermissions,
        PageTableEntry, TlbTag,
    },
    memory::Frame,
};

#[cfg(target_arch = "riscv64")]
const KERNEL_OFFSET: usize = 0xffff_ffbf_7fe0_0000;
#[cfg(target_arch = "loongarch64")]
const KERNEL_OFFSET: usize = 0xffff_8000_0000_0000;
#[cfg(target_arch = "riscv64")]
const UART: usize = arch::riscv64::boot::UART_ADDRESS;
#[cfg(target_arch = "loongarch64")]
const UART: usize = arch::loongarch64::boot::UART_ADDRESS;

const MAX_LEVELS: usize = 4;
const TEST_ADDRESS: usize = 0x1_0000;
const CODE_ADDRESS: usize = 0x2_0000;

#[repr(C, align(4096))]
struct FrameBytes([u8; PAGE_SIZE]);

static mut TABLES: [FrameBytes; 2 * MAX_LEVELS] =
    [const { FrameBytes([0; PAGE_SIZE]) }; 2 * MAX_LEVELS];
static mut DATA: [FrameBytes; 2] = [const { FrameBytes([0; PAGE_SIZE]) }; 2];
static mut CODE: FrameBytes = FrameBytes([0; PAGE_SIZE]);
static CONSOLE: AtomicUsize = AtomicUsize::new(UART);

unsafe extern "C" {
    static _sbss: u8;
    static _ebss: u8;
}

struct Tables {
    root: Frame,
    leaf: Frame,
}

impl Tables {
    fn new(mmu: &dyn Mmu, base: u64) -> Self {
        let layout = mmu.layout();
        let root = Frame::new(base).unwrap();
        let mut words = [0; PAGE_SIZE / size_of::<u64>()];
        mmu.read_frame(arch::boot::kernel_image().boot_tables.start, 0, &mut words)
            .unwrap();
        mmu.write_frame(base, 0, &words).unwrap();
        let mut table = root;
        for level in (1..layout.levels).rev() {
            let child =
                Frame::new(base + (layout.levels - level) as u64 * PAGE_SIZE as u64).unwrap();
            mmu.zero_frame(child.address()).unwrap();
            assert_eq!(
                mmu.read_entry(table, 0, level).unwrap(),
                PageTableEntry::Empty
            );
            mmu.write_entry(table, 0, level, PageTableEntry::Table(child))
                .unwrap();
            table = child;
        }
        Self { root, leaf: table }
    }

    fn set(&self, mmu: &dyn Mmu, address: usize, entry: PageTableEntry) -> Result<(), MmuError> {
        mmu.write_entry(self.leaf, address / PAGE_SIZE, 0, entry)
    }

    fn get(&self, mmu: &dyn Mmu, address: usize) -> Result<PageTableEntry, MmuError> {
        mmu.read_entry(self.leaf, address / PAGE_SIZE, 0)
    }
}

fn physical(address: usize) -> u64 {
    address.wrapping_sub(KERNEL_OFFSET) as u64
}

fn mapping(physical_address: u64, permissions: PagePermissions) -> PageTableEntry {
    PageTableEntry::Mapping(PageMapping {
        physical_address,
        attributes: PageAttributes {
            permissions,
            memory_type: MemoryType::Normal,
            user_accessible: false,
            global: false,
        },
    })
}

/// # Safety
///
/// May only be called by the boot entry point of the test image when the higher-half mapping and boot stack are valid.
#[unsafe(no_mangle)]
unsafe extern "C" fn __wrap__start_native() -> ! {
    let mut cursor = core::ptr::addr_of!(_sbss) as usize;
    let end = core::ptr::addr_of!(_ebss) as usize;
    while cursor < end {
        // SAFETY: cursor must lie within BSS not yet used by the boot entry point.
        unsafe { (cursor as *mut u8).write_volatile(0) };
        cursor += 1;
    }
    // SAFETY: The address must be the boot UART mapping of the current ISA and must be used only by the test.
    let uart = unsafe { Uart::new(UART) };
    uart.init().unwrap();
    test_main();
    halt()
}

#[testkit::ktest]
fn mappings() {
    // SAFETY: The test exclusively owns the mapped and initialized boot console.
    let uart = unsafe { Uart::new(UART) };
    uart.write(format_args!("MMU tests started\n")).unwrap();
    uart_tests::run(&uart);
    arch::hardware::bind();
    let mmu = kernel::hardware::mmu();
    let base = physical(core::ptr::addr_of!(TABLES) as usize);
    let first = Tables::new(mmu, base);
    let second = Tables::new(mmu, base + (MAX_LEVELS * PAGE_SIZE) as u64);
    let data = physical(core::ptr::addr_of!(DATA) as usize);
    run_entries(mmu, &first, data);
    run_global_entries(mmu, &first, data);
    run_empty_tables(mmu, &first, data);
    run_mapped_tables(mmu, &first, data);
    run_frame_access(mmu, data);
    run_tagged_roots(mmu, &first, &second, data);
    uart.write(format_args!("MMU tests passed\n")).unwrap();
}

fn run_tagged_roots(mmu: &dyn Mmu, first: &Tables, second: &Tables, data: u64) {
    let first_tag = TlbTag::new();
    let second_tag = TlbTag::new();
    let unused_tag = TlbTag::new();
    first
        .set(mmu, TEST_ADDRESS, mapping(data, PagePermissions::ReadWrite))
        .unwrap();
    second
        .set(
            mmu,
            TEST_ADDRESS,
            mapping(data + PAGE_SIZE as u64, PagePermissions::ReadWrite),
        )
        .unwrap();
    mmu.write_frame(data, 0, &[41]).unwrap();
    mmu.write_frame(data + PAGE_SIZE as u64, 0, &[73]).unwrap();
    mmu.switch_root(first.root, Some(&first_tag)).unwrap();
    assert_eq!(read_test(), 41);
    let mut word = [0];
    let memory = kernel::hardware::memory();
    memory
        .read_mapped_frame(TEST_ADDRESS, 0, &mut word)
        .unwrap();
    assert_eq!(word, [41]);
    memory.write_mapped_frame(TEST_ADDRESS, 0, &[42]).unwrap();
    assert_eq!(read_test(), 42);
    assert_eq!(
        memory.write_mapped_frame(TEST_ADDRESS, PAGE_SIZE / 8, &[1]),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(
        memory.read_mapped_frame(TEST_ADDRESS + 1, 0, &mut word),
        Err(MmuError::InvalidAlignment)
    );
    mmu.invalidate_page(TEST_ADDRESS, Some(&unused_tag))
        .unwrap();
    mmu.invalidate_address_space(Some(&unused_tag));
    assert_eq!(
        mmu.invalidate_page(1usize << 55, Some(&unused_tag)),
        Err(MmuError::InvalidAddress)
    );
    for _ in 0..3 {
        mmu.switch_root(second.root, Some(&second_tag)).unwrap();
        assert_eq!(read_test(), 73);
        mmu.switch_root(first.root, Some(&first_tag)).unwrap();
        assert_eq!(read_test(), 42);
    }
    mmu.switch_root(second.root, Some(&second_tag)).unwrap();
    first
        .set(
            mmu,
            TEST_ADDRESS,
            mapping(data + PAGE_SIZE as u64, PagePermissions::ReadOnly),
        )
        .unwrap();
    // The first root's cached translation must be revoked while the second root is active.
    mmu.invalidate_page(TEST_ADDRESS, Some(&first_tag)).unwrap();
    assert_eq!(read_test(), 73);
    mmu.switch_root(first.root, Some(&first_tag)).unwrap();
    assert_eq!(read_test(), 73);
    memory
        .read_mapped_frame(TEST_ADDRESS, 0, &mut word)
        .unwrap();
    assert_eq!(word, [73]);
    mmu.switch_root(second.root, Some(&second_tag)).unwrap();
    first
        .set(mmu, TEST_ADDRESS, mapping(data, PagePermissions::ReadOnly))
        .unwrap();
    mmu.invalidate_address_space(Some(&first_tag));
    assert_eq!(read_test(), 73);
    mmu.switch_root(first.root, Some(&first_tag)).unwrap();
    assert_eq!(read_test(), 42);
    run_asid_rollover(mmu, first, second, &first_tag, &second_tag);
    first.set(mmu, TEST_ADDRESS, PageTableEntry::Empty).unwrap();
    mmu.invalidate_address_space(Some(&first_tag));
    assert_eq!(first.get(mmu, TEST_ADDRESS).unwrap(), PageTableEntry::Empty);
    // Continue the untagged code-publication scenario under ASID zero.
    mmu.switch_root(first.root, None).unwrap();
    publish_code(mmu, first);
}

fn run_asid_rollover(
    mmu: &dyn Mmu,
    first: &Tables,
    second: &Tables,
    first_tag: &TlbTag,
    second_tag: &TlbTag,
) {
    let generation = first_tag.load() >> 16;
    if generation == 0 {
        return;
    }
    let mut rolled_over = false;
    for _ in 0..u16::MAX {
        let fresh = TlbTag::new();
        mmu.switch_root(second.root, Some(&fresh)).unwrap();
        assert_ne!(fresh.load() as u16, 0);
        assert_eq!(read_test(), 73);
        if fresh.load() >> 16 != generation {
            rolled_over = true;
            break;
        }
    }
    assert!(rolled_over);
    mmu.invalidate_page(TEST_ADDRESS, Some(first_tag)).unwrap();
    mmu.invalidate_address_space(Some(second_tag));
    assert_eq!(
        mmu.invalidate_page(1usize << 55, Some(first_tag)),
        Err(MmuError::InvalidAddress)
    );
    mmu.switch_root(first.root, Some(first_tag)).unwrap();
    assert_eq!(read_test(), 42);
    mmu.switch_root(second.root, Some(second_tag)).unwrap();
    assert_eq!(read_test(), 73);
    mmu.switch_root(first.root, Some(first_tag)).unwrap();
    assert_eq!(read_test(), 42);
}

fn run_global_entries(mmu: &dyn Mmu, tables: &Tables, data: u64) {
    let slot = TEST_ADDRESS / PAGE_SIZE;
    for level in 0..=1 {
        let size = (PAGE_SIZE as u64) << (9 * level);
        let mut mapping = PageMapping {
            physical_address: data & !(size - 1),
            attributes: PageAttributes {
                permissions: PagePermissions::ReadWrite,
                memory_type: MemoryType::Normal,
                user_accessible: false,
                global: true,
            },
        };
        for permissions in [
            PagePermissions::ReadOnly,
            PagePermissions::ReadWrite,
            PagePermissions::ReadExecute,
            PagePermissions::ExecuteOnly,
        ] {
            mapping.attributes.permissions = permissions;
            let entry = PageTableEntry::Mapping(mapping);
            mmu.write_entry(tables.leaf, slot, level, entry).unwrap();
            assert_eq!(mmu.read_entry(tables.leaf, slot, level).unwrap(), entry);
        }
        let original = mmu.read_entry(tables.leaf, slot, level).unwrap();
        for (user, permissions) in [
            (true, PagePermissions::ReadOnly),
            (false, PagePermissions::NoAccess),
        ] {
            mapping.attributes.user_accessible = user;
            mapping.attributes.permissions = permissions;
            assert_eq!(
                mmu.write_entry(tables.leaf, slot, level, PageTableEntry::Mapping(mapping)),
                Err(MmuError::InvalidAttributes)
            );
            assert_eq!(mmu.read_entry(tables.leaf, slot, level).unwrap(), original);
            mapping.attributes.global = false;
            mmu.write_entry(tables.leaf, slot, level, PageTableEntry::Mapping(mapping))
                .unwrap();
            let mut raw = [0];
            mmu.read_frame(tables.leaf.address(), slot, &mut raw)
                .unwrap();
            #[cfg(target_arch = "riscv64")]
            {
                raw[0] |= 1 << 5;
            }
            #[cfg(target_arch = "loongarch64")]
            {
                raw[0] |= if level == 0 { 1 << 6 } else { 1 << 12 };
            }
            mmu.write_frame(tables.leaf.address(), slot, &raw).unwrap();
            assert_eq!(
                mmu.read_entry(tables.leaf, slot, level),
                Err(MmuError::InvalidAttributes)
            );
            mmu.write_entry(tables.leaf, slot, level, original).unwrap();
            mapping.attributes.global = true;
        }
        mmu.write_entry(tables.leaf, slot, level, PageTableEntry::Empty)
            .unwrap();
    }
}

fn run_entries(mmu: &dyn Mmu, tables: &Tables, data: u64) {
    assert_eq!(
        tables.get(mmu, TEST_ADDRESS).unwrap(),
        PageTableEntry::Empty
    );
    for permissions in [
        PagePermissions::NoAccess,
        PagePermissions::ReadOnly,
        PagePermissions::ReadWrite,
        PagePermissions::ReadExecute,
        PagePermissions::ExecuteOnly,
    ] {
        let entry = mapping(data, permissions);
        tables.set(mmu, TEST_ADDRESS, entry).unwrap();
        assert_eq!(tables.get(mmu, TEST_ADDRESS).unwrap(), entry);
        check_walk(mmu, tables, TEST_ADDRESS + 1, entry);
    }
    let original = tables.get(mmu, TEST_ADDRESS).unwrap();
    assert_eq!(
        tables.set(
            mmu,
            TEST_ADDRESS,
            mapping(data + 1, PagePermissions::ReadOnly)
        ),
        Err(MmuError::InvalidAlignment)
    );
    assert_eq!(
        tables.set(
            mmu,
            TEST_ADDRESS,
            mapping(!(PAGE_SIZE as u64 - 1), PagePermissions::ReadOnly)
        ),
        Err(MmuError::InvalidAddress)
    );
    assert_eq!(
        tables.set(mmu, TEST_ADDRESS, PageTableEntry::Table(tables.root)),
        Err(MmuError::InvalidTable)
    );
    assert_eq!(
        mmu.read_entry(tables.leaf, PAGE_SIZE / 8, 0),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(
        mmu.read_entry(tables.root, 0, mmu.layout().levels),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(tables.get(mmu, TEST_ADDRESS).unwrap(), original);
    run_device_entries(mmu, tables, data);
    tables
        .set(mmu, TEST_ADDRESS, PageTableEntry::Empty)
        .unwrap();
    check_walk(mmu, tables, TEST_ADDRESS, PageTableEntry::Empty);
    assert_eq!(mmu.synchronize_code(19..19), Ok(()));
    assert_eq!(
        mmu.synchronize_code(core::ops::Range { start: 19, end: 0 }),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(
        mmu.invalidate_page(1usize << 55, None),
        Err(MmuError::InvalidAddress)
    );
    assert_eq!(
        mmu.synchronize_frame(Frame::new(!(PAGE_SIZE as u64 - 1)).unwrap()),
        Err(MmuError::InvalidAddress)
    );
}

fn check_walk(mmu: &dyn Mmu, tables: &Tables, address: usize, entry: PageTableEntry) {
    let levels = mmu.layout().levels;
    let physical_start = tables.root.address();
    let start = (physical_start as usize).wrapping_add(KERNEL_OFFSET);
    let mapping = start..start + levels * PAGE_SIZE;
    // SAFETY: The test owns these page tables, and the boot mapping covers their static storage.
    let walk = mmu
        .walk_mapped(tables.root, address, physical_start, mapping.clone())
        .unwrap();
    assert_eq!(walk.entry, entry);
    assert_eq!(walk.level, 0);
    assert_eq!(walk.tables[0], Some(tables.leaf));
    assert_eq!(walk.tables[levels - 1], Some(tables.root));
    let hole = 1 << (PAGE_SIZE.trailing_zeros() + 9 * (levels as u32 - 1));
    let walk = mmu
        .walk_mapped(tables.root, hole, physical_start, mapping.clone())
        .unwrap();
    assert_eq!(walk.entry, PageTableEntry::Empty);
    assert_eq!(walk.level, levels - 1);
    assert!(walk.tables[..levels - 1].iter().all(Option::is_none));
    assert!(matches!(
        mmu.walk_mapped(
            tables.root,
            address,
            physical_start,
            start..start + PAGE_SIZE
        ),
        Err(MmuError::InvalidAddress)
    ));
}

fn run_empty_tables(mmu: &dyn Mmu, tables: &Tables, data: u64) {
    assert!(mmu.table_is_empty(tables.leaf, 0).unwrap());
    assert!(
        !mmu.table_is_empty(tables.root, mmu.layout().levels - 1)
            .unwrap()
    );
    let last = PAGE_SIZE / size_of::<u64>() - 1;
    for slot in [0, last] {
        let address = slot * PAGE_SIZE;
        let entry = mapping(data, PagePermissions::NoAccess);
        tables.set(mmu, address, entry).unwrap();
        assert!(!mmu.table_is_empty(tables.leaf, 0).unwrap());
        assert_eq!(tables.get(mmu, address).unwrap(), entry);
        tables.set(mmu, address, PageTableEntry::Empty).unwrap();
        assert!(mmu.table_is_empty(tables.leaf, 0).unwrap());
    }
    assert_eq!(
        mmu.table_is_empty(tables.leaf, mmu.layout().levels),
        Err(MmuError::InvalidRange)
    );
    mmu.write_frame(tables.leaf.address(), last, &[u64::MAX])
        .unwrap();
    assert_eq!(
        mmu.table_is_empty(tables.leaf, 0),
        Err(MmuError::InvalidTable)
    );
    let mut words = [0];
    mmu.read_frame(tables.leaf.address(), last, &mut words)
        .unwrap();
    assert_eq!(words, [u64::MAX]);
    mmu.write_frame(tables.leaf.address(), last, &[0]).unwrap();
    assert!(mmu.table_is_empty(tables.leaf, 0).unwrap());
}

fn run_mapped_tables(mmu: &dyn Mmu, first: &Tables, data: u64) {
    let leaf = (first.leaf.address() as usize).wrapping_add(KERNEL_OFFSET);
    let src_root = (data as usize).wrapping_add(KERNEL_OFFSET);
    let dst_root = src_root + PAGE_SIZE;
    let entry = mapping(data, PagePermissions::ReadWrite);
    // SAFETY: The test exclusively owns `first.leaf` and both `DATA` pages in the boot mapping.
    assert!(mmu.mapped_table_is_empty(leaf, 0).unwrap());
    mmu.write_mapped_entry(leaf, 3, 0, entry).unwrap();
    assert_eq!(mmu.read_mapped_entry(leaf, 3, 0).unwrap(), entry);
    assert!(!mmu.mapped_table_is_empty(leaf, 0).unwrap());
    assert_eq!(
        mmu.write_mapped_entry(leaf + 1, 0, 0, entry),
        Err(MmuError::InvalidAlignment)
    );
    assert_eq!(
        mmu.write_mapped_entry(leaf, 3, 0, PageTableEntry::Table(first.root)),
        Err(MmuError::InvalidTable)
    );
    assert_eq!(mmu.read_mapped_entry(leaf, 3, 0).unwrap(), entry);
    mmu.write_mapped_entry(leaf, 3, 0, PageTableEntry::Empty)
        .unwrap();
    assert!(mmu.mapped_table_is_empty(leaf, 0).unwrap());

    let levels = mmu.layout().levels;
    let total = PAGE_SIZE / size_of::<u64>();
    let upper = total / 2;
    let branch = PageTableEntry::Table(first.leaf);
    let memory = kernel::hardware::memory();
    memory.zero_mapped_frame(src_root).unwrap();
    memory.zero_mapped_frame(dst_root).unwrap();
    for slot in upper..total {
        mmu.write_mapped_entry(src_root, slot, levels - 1, branch)
            .unwrap();
    }
    mmu.write_mapped_entry(src_root, upper, levels - 1, PageTableEntry::Empty)
        .unwrap();
    assert_eq!(
        mmu.copy_mapped_kernel_entries(src_root, dst_root),
        Err(MmuError::InvalidTable)
    );
    assert_eq!(
        mmu.read_mapped_entry(dst_root, upper + 1, levels - 1)
            .unwrap(),
        PageTableEntry::Empty
    );
    mmu.write_mapped_entry(src_root, upper, levels - 1, branch)
        .unwrap();
    mmu.copy_mapped_kernel_entries(src_root, dst_root).unwrap();
    assert_eq!(
        mmu.read_mapped_entry(dst_root, upper - 1, levels - 1)
            .unwrap(),
        PageTableEntry::Empty
    );
    assert_eq!(
        mmu.read_mapped_entry(dst_root, upper, levels - 1).unwrap(),
        branch
    );
    assert_eq!(
        mmu.read_mapped_entry(dst_root, total - 1, levels - 1)
            .unwrap(),
        branch
    );
    memory.zero_mapped_frame(src_root).unwrap();
    memory.zero_mapped_frame(dst_root).unwrap();
}

fn run_device_entries(mmu: &dyn Mmu, tables: &Tables, data: u64) {
    let mut device = PageMapping {
        physical_address: data,
        attributes: PageAttributes {
            permissions: PagePermissions::ReadOnly,
            memory_type: MemoryType::Device,
            user_accessible: false,
            global: false,
        },
    };
    #[cfg(target_arch = "riscv64")]
    assert_eq!(
        tables.set(mmu, TEST_ADDRESS, PageTableEntry::Mapping(device)),
        Err(MmuError::Unsupported)
    );
    #[cfg(target_arch = "loongarch64")]
    {
        tables
            .set(mmu, TEST_ADDRESS, PageTableEntry::Mapping(device))
            .unwrap();
        assert_eq!(
            tables.get(mmu, TEST_ADDRESS).unwrap(),
            PageTableEntry::Mapping(device)
        );
    }
    device.attributes.permissions = PagePermissions::ReadExecute;
    assert_eq!(
        tables.set(mmu, TEST_ADDRESS, PageTableEntry::Mapping(device)),
        Err(MmuError::InvalidAttributes)
    );
}

fn run_frame_access(mmu: &dyn Mmu, address: u64) {
    let mut words = [u64::MAX; PAGE_SIZE / size_of::<u64>()];
    mmu.zero_frame(address).unwrap();
    mmu.read_frame(address, 0, &mut words).unwrap();
    assert_eq!(words, [0; PAGE_SIZE / size_of::<u64>()]);
    let mapped = (address as usize).wrapping_add(KERNEL_OFFSET);
    let memory = kernel::hardware::memory();
    {
        // SAFETY: This test exclusively owns the mapped data page during atomic access.
        let atomic = memory.mapped_atomic_words(mapped).unwrap();
        atomic[0].store(17, Ordering::Relaxed);
        atomic[atomic.len() - 1].store(29, Ordering::Relaxed);
        assert_eq!(atomic[0].load(Ordering::Relaxed), 17);
        assert_eq!(atomic[atomic.len() - 1].load(Ordering::Relaxed), 29);
    }
    assert!(matches!(
        memory.mapped_atomic_words(mapped + 1),
        Err(MmuError::InvalidAlignment)
    ));
    mmu.read_frame(address, 0, &mut words).unwrap();
    assert_eq!(words[0], 17);
    assert_eq!(words[words.len() - 1], 29);
    assert!(words[1..words.len() - 1].iter().all(|word| *word == 0));
    mmu.zero_frame(address).unwrap();
    let last = words.len() - 1;
    mmu.write_frame(address, last, &[41]).unwrap();
    assert_eq!(
        mmu.write_frame(address, last, &[73, 42]),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(
        mmu.read_frame(address, usize::MAX, &mut []),
        Err(MmuError::InvalidRange)
    );
    assert_eq!(mmu.zero_frame(address + 1), Err(MmuError::InvalidAlignment));
    mmu.read_frame(address, 0, &mut words).unwrap();
    assert_eq!(words[last], 41);
    assert!(words[..last].iter().all(|word| *word == 0));
    mmu.zero_frame(address).unwrap();
    mmu.read_frame(address, 0, &mut words).unwrap();
    assert_eq!(words, [0; PAGE_SIZE / size_of::<u64>()]);
    run_mapped_copy(mapped);
}

fn run_mapped_copy(first: usize) {
    let second = first + PAGE_SIZE;
    let memory = kernel::hardware::memory();
    // SAFETY: `DATA` provides two exclusively owned writable pages in the boot mapping.
    memory.zero_mapped_frame(first).unwrap();
    memory.zero_mapped_frame(second).unwrap();
    memory
        .write_mapped_bytes(first, 4, &[1, 2, 3, 4, 5, 6])
        .unwrap();
    memory
        .copy_mapped_bytes(first, 4, second, PAGE_SIZE - 6, 6)
        .unwrap();
    // Overlapping copy within the same page must preserve all source bytes.
    memory.copy_mapped_bytes(first, 4, first, 6, 4).unwrap();
    let mut check_first = [0; 6];
    let mut check_second = [0; 6];
    memory
        .read_mapped_bytes(first, 4, &mut check_first)
        .unwrap();
    memory
        .read_mapped_bytes(second, PAGE_SIZE - 6, &mut check_second)
        .unwrap();
    assert_eq!(check_first, [1, 2, 1, 2, 3, 4]);
    assert_eq!(check_second, [1, 2, 3, 4, 5, 6]);
    assert_eq!(
        memory.copy_mapped_bytes(first + 1, 0, second, 0, 4),
        Err(MmuError::InvalidAlignment)
    );
    assert_eq!(
        memory.copy_mapped_bytes(first, PAGE_SIZE - 2, second, PAGE_SIZE - 4, 4),
        Err(MmuError::InvalidRange)
    );
    memory
        .read_mapped_bytes(second, PAGE_SIZE - 6, &mut check_second)
        .unwrap();
    assert_eq!(check_second, [1, 2, 3, 4, 5, 6]);
    memory.zero_mapped_frame(first).unwrap();
    memory.zero_mapped_frame(second).unwrap();
}

fn read_test() -> u8 {
    // SAFETY: TEST_ADDRESS must be mapped by the current page table to a valid data page.
    unsafe { (TEST_ADDRESS as *const u8).read_volatile() }
}

fn publish_code(mmu: &dyn Mmu, tables: &Tables) {
    let address = core::ptr::addr_of!(CODE) as usize;
    for (source, expected) in [
        (answer_42 as *const u8, 42usize),
        (answer_43 as *const u8, 43usize),
    ] {
        // SAFETY: source must point to the two-instruction test function, and CODE must be an exclusively writable page.
        unsafe {
            core::ptr::copy_nonoverlapping(source, core::ptr::addr_of_mut!(CODE).cast::<u8>(), 8);
        };
        if expected == 42 {
            mmu.synchronize_frame(Frame::new(physical(address)).unwrap())
                .unwrap();
        } else {
            mmu.synchronize_code(address..address + 8).unwrap();
        }
        tables
            .set(
                mmu,
                CODE_ADDRESS,
                mapping(physical(address), PagePermissions::ReadExecute),
            )
            .unwrap();
        mmu.invalidate_page(CODE_ADDRESS, None).unwrap();
        // SAFETY: CODE_ADDRESS must contain a synchronized parameterless C ABI test function.
        let execute: extern "C" fn() -> usize = unsafe { core::mem::transmute(CODE_ADDRESS) };
        assert_eq!(execute(), expected);
        tables
            .set(mmu, CODE_ADDRESS, PageTableEntry::Empty)
            .unwrap();
        mmu.invalidate_page(CODE_ADDRESS, None).unwrap();
    }
}

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
extern "C" fn answer_42() -> usize {
    core::arch::naked_asm!(".option norvc", "li a0, 42", "ret");
}

#[cfg(target_arch = "riscv64")]
#[unsafe(naked)]
extern "C" fn answer_43() -> usize {
    core::arch::naked_asm!(".option norvc", "li a0, 43", "ret");
}

#[cfg(target_arch = "loongarch64")]
#[unsafe(naked)]
extern "C" fn answer_42() -> usize {
    core::arch::naked_asm!("addi.d $a0, $zero, 42", "jirl $zero, $ra, 0");
}

#[cfg(target_arch = "loongarch64")]
#[unsafe(naked)]
extern "C" fn answer_43() -> usize {
    core::arch::naked_asm!("addi.d $a0, $zero, 43", "jirl $zero, $ra, 0");
}

fn halt() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    // SAFETY: UART must keep its boot mapping and must be used only by the test.
    let uart = unsafe { Uart::new(CONSOLE.load(Ordering::Relaxed)) };
    let _ = uart.emergency_write(format_args!("MMU tests failed: {info}\n"));
    halt()
}
