# Memory Management

`kernel/src/memory/` implements Arona's safe physical memory allocator, per-frame reference/permission tracking, virtual address spaces, kernel direct map, slab heap, kernel stacks, and cross-boundary memory buffers.

## Module Organization

```text
kernel/src/memory/
├── mod.rs          # MemoryManager (MEMORY_MANAGER), pool/Vmo entry points
├── phys/
│   ├── mod.rs      # MemoryRegion, FrameOwner, FramePurpose, OwnedFrames, RAII refs
│   ├── buddy.rs    # FrameAllocator (per-region, per-pool buddy allocator)
│   └── metadata.rs # FrameMetadata (8-word per-frame records & W^X tracking)
├── virt/
│   ├── mod.rs      # AddressSpace, USER_ADDRESS_RANGE
│   ├── index.rs    # MappingIndex, MappingJournal, MappingOptions, MappingRights
│   ├── ops.rs      # Map / unmap / protect / page-table edits
│   ├── user.rs     # UserMemory (safe kernel <-> user space access)
│   └── device.rs   # DeviceMapping, UserDeviceMapping
├── vmo.rs          # Vmo (user-facing shared memory capability object)
├── direct_map.rs   # DirectMap (shared kernel RAM mapping + W^X control)
├── paging.rs       # PageTable (kernel/user roots, TlbTag, ASID & SoftTLB support)
├── heap.rs         # HeapAllocator (size-classed SlabAllocator + large allocations)
├── stack.rs        # KernelStack (16-frame stack + guard page + 24-slot cache)
└── buffer.rs       # MemoryBuffer (temporary pinned FrameAccessReference buffer)
```

## Physical Memory (`phys/`)

### Regions and Pools

Boot discovery provides `MemoryRegion` entries with states `Available`, `BootReserved` (reclaimable via `MemoryManager::reclaim_reserved`), `Reserved`, and `NoMap`. `FrameAllocator` carves `Available` RAM into two `FramePool`s:
- **`FramePool::Kernel`**: Initialized with `KERNEL_POOL_FRAMES` (32 MiB) for page tables, kernel stacks, heap slabs, and internal allocations.
- **`FramePool::User`**: All remaining available RAM, backing user `Vmo` allocations.

Free frames are managed per region and per pool as a **buddy allocator** (`1 << order` contiguous, naturally aligned frames), supporting both general multi-frame allocations (`allocate_frames`) and power-of-two aligned contiguous allocations (`allocate_contiguous_frames` for huge pages or DMA).

### Frame Metadata and W^X Tracking

Every managed physical frame has an 8-word (`64`-byte) `FrameRecord` in `FrameMetadata` (stored in `FrameState::Metadata` pages):
- Tracks frame state (`Free`, `Allocated`, `Metadata`, `Reserved`), owning pool, run length, and owner tag.
- Tracks reference counts by `ReferenceKind` (`Mapping`, `Dma`, `Temporary`) and access counts by `FrameAccess` (`Read`, `Write`, `Execute`, `WriteExecute`).
- Enforces **W^X**: `DUAL_WX_FRAMES` and `FrameMetadata` prevent a frame from being simultaneously writable and executable in normal mappings, and coordinate with `DirectMap` so executable frames are never left writable in the kernel direct map.

### `OwnedFrames` vs. `Vmo`

- **`OwnedFrames`** (`phys/mod.rs`): Kernel-internal RAII owner of allocated frames without handle-owner accounting. Used for page tables, `KernelStack`, and `HeapAllocator` slabs.
- **`Vmo`** (`vmo.rs`): User-facing shared memory capability object (`ObjectType::Memory`) wrapping `OwnedFrames` with `handle_owners: AtomicU64`. `MemoryManager::allocate` returns a `Vmo`, which can be mapped into multiple `AddressSpace`s or transferred across IPC channels.

## Virtual Memory (`virt/`, `paging.rs`, `direct_map.rs`)

### `PageTable` and `DirectMap`

`PageTable` (`paging.rs`) wraps `hardware::mmu()` operations:
- The kernel `AddressSpace` owns the shared upper-half page-table branches (`copy_kernel_entries` copies them into every new user `PageTable` root).
- Each `PageTable` carries a `TlbTag` used by `arch/src/paging.rs` (`AsidState`) for ASID generation tracking and selective TLB invalidation.
- `DirectMap` (`direct_map.rs`) maps all managed RAM into the shared kernel half. Before `DirectMap` is active, metadata and frame copies use `Mmu::read_frame` / `write_frame` through `PAGE_TABLE_WINDOW`; once active, `DirectMap::active_address(frame)` provides direct virtual access via `hardware::memory()`.

### `AddressSpace` (`virt/`)

User tasks use `AddressSpace::new()` bounded to `USER_ADDRESS_RANGE` (`0x1_0000..0x40_0000_0000`):
- **`index.rs` & `ops.rs`**: `MappingIndex` records every active virtual reservation and mapped `Vmo` or `DeviceMapping` range. `MappingJournal` ensures multi-page operations roll back cleanly on partial failure.
- **`user.rs` (`UserMemory`)**: Translates and pins user virtual ranges (with a per-`AddressSpace` `SoftTlbEntry` cache) for safe kernel reads and writes.
- **`device.rs`**: `DeviceMapping` maps `MemoryType::Device` MMIO ranges into kernel space; `UserDeviceMapping` delegates device MMIO ranges into user `AddressSpace`s.

## Kernel Heap, Stacks, and Buffers

- **Kernel Heap (`heap.rs`)**: `HeapAllocator` routes small allocations through a 9-class `SlabAllocator` (starting at 16 bytes, backed by kernel frames) and large allocations through direct or mapped kernel frames. `arch/src/allocator.rs` wires `#[global_allocator]` to `MemoryManager::allocate_raw_heap` / `deallocate_raw_heap`. Idle slabs and stacks can be reclaimed via `MemoryManager::reclaim_heap()`.
- **Kernel Stacks (`stack.rs`)**: `KernelStack::new(16)` allocates a 16-frame stack paired with an unmapped guard page in the kernel address space, caching up to 24 freed stacks for fast reuse.
- **Memory Buffers (`buffer.rs`)**: `MemoryBuffer` pins up to 4 `FrameAccessReference`s inline (or on the heap for larger transfers) so `boot`, `ipc`, and `syscall` can safely read/write arbitrary byte ranges across physical frames.
