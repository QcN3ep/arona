# 内存管理

`kernel/src/memory/` 实现了 Arona 的安全物理内存分配器、逐帧引用与权限追踪、虚拟地址空间、内核直接映射、Slab 堆、内核栈以及跨边界内存缓冲区。

## 模块结构

```text
kernel/src/memory/
├── mod.rs          # MemoryManager (MEMORY_MANAGER)、内存池与 Vmo 入口
├── phys/
│   ├── mod.rs      # MemoryRegion、FrameOwner、FramePurpose、OwnedFrames 与 RAII 引用
│   ├── buddy.rs    # FrameAllocator（按区域、按池管理的伙伴分配器）
│   └── metadata.rs # FrameMetadata（每页帧 8 字元数据记录与 W^X 追踪）
├── virt/
│   ├── mod.rs      # AddressSpace、USER_ADDRESS_RANGE
│   ├── index.rs    # MappingIndex、MappingJournal、MappingOptions、MappingRights
│   ├── ops.rs      # 映射、解除映射、权限修改与页表编辑
│   ├── user.rs     # UserMemory（安全的内核 <-> 用户态内存访问）
│   └── device.rs   # DeviceMapping、UserDeviceMapping
├── vmo.rs          # Vmo（面向用户态的共享内存能力对象）
├── direct_map.rs   # DirectMap（共享内核 RAM 映射与 W^X 控制）
├── paging.rs       # PageTable（内核/用户根页表、TlbTag、ASID 与 SoftTLB 支持）
├── heap.rs         # HeapAllocator（分级 SlabAllocator 与大块内存分配）
├── stack.rs        # KernelStack（16 页栈 + 保护页 + 24 槽位缓存）
└── buffer.rs       # MemoryBuffer（临时固定 FrameAccessReference 的字节缓冲区）
```

## 物理内存管理（`phys/`）

### 内存区域与内存池

引导阶段提供的 `MemoryRegion` 包含四种状态：`Available`、`BootReserved`（可通过 `MemoryManager::reclaim_reserved` 回收）、`Reserved` 与 `NoMap`。`FrameAllocator` 将 `Available` 内存划分为两个 `FramePool`：
- **`FramePool::Kernel`**：初始保留 `KERNEL_POOL_FRAMES`（32 MiB），专用于页表、内核栈、堆 Slab 及内核内部对象。
- **`FramePool::User`**：其余所有可用 RAM，用于分配用户态 `Vmo`。

空闲页帧按区域与内存池以**伙伴分配器（Buddy Allocator）**组织（`1 << order` 个连续且自然对齐的页帧），同时支持普通多页分配（`allocate_frames`）与 2 的幂对齐的连续分配（`allocate_contiguous_frames`，用于大页或 DMA）。

### 页帧元数据与 W^X 追踪

每个受管物理页帧在 `FrameMetadata`（存放在 `FrameState::Metadata` 页帧中）中都对应一条 8 字（`64` 字节）的 `FrameRecord`：
- 记录页帧状态（`Free`、`Allocated`、`Metadata`、`Reserved`）、所属内存池、连续段长度与所有者标签。
- 按 `ReferenceKind`（`Mapping`、`Dma`、`Temporary`）追踪引用计数，并按 `FrameAccess`（`Read`、`Write`、`Execute`、`WriteExecute`）追踪活跃访问计数。
- 强制执行 **W^X**：`DUAL_WX_FRAMES` 与 `FrameMetadata` 阻止页帧在常规映射中同时拥有可写与可执行权限，并与 `DirectMap` 协同，确保可执行页帧在内核直接映射中不会保持可写。

### `OwnedFrames` 与 `Vmo`

- **`OwnedFrames`**（`phys/mod.rs`）：内核内部使用的 RAII 页帧所有权类型，不进行句柄所有权计数，用于页表、内核栈与堆 Slab。
- **`Vmo`**（`vmo.rs`）：面向用户态的共享内存能力对象（`ObjectType::Memory`），在 `OwnedFrames` 之上增加了 `handle_owners: AtomicU64`。`MemoryManager::allocate` 返回 `Vmo`，可同时映射进多个 `AddressSpace` 或通过 IPC 通道传递。

## 虚拟内存（`virt/`、`paging.rs`、`direct_map.rs`）

### `PageTable` 与 `DirectMap`

`PageTable`（`paging.rs`）封装了 `hardware::mmu()` 操作：
- 内核 `AddressSpace` 持有高半区共享页表分支，新建用户 `PageTable` 根页表时会通过 `copy_kernel_entries` 复制这些高半区表项。
- 每个 `PageTable` 携带 `TlbTag`，供 `arch/src/paging.rs`（`AsidState`）跟踪 ASID 代次与执行选择性 TLB 刷新。
- `DirectMap`（`direct_map.rs`）将全部受管 RAM 映射到共享内核半区。在 `DirectMap` 激活前，元数据与页帧读写通过 `PAGE_TABLE_WINDOW` 经由 `Mmu::read_frame` / `write_frame` 完成；激活后，可通过 `DirectMap::active_address(frame)` 经 `hardware::memory()` 直接访问。

### `AddressSpace`（`virt/`）

用户任务使用限定在 `USER_ADDRESS_RANGE`（`0x1_0000..0x40_0000_0000`）内的 `AddressSpace::new()`：
- **`index.rs` 与 `ops.rs`**：`MappingIndex` 记录所有活跃的虚拟地址保留区间及已映射的 `Vmo` / `DeviceMapping`；`MappingJournal` 确保跨多页操作在部分失败时能够完整回滚。
- **`user.rs`（`UserMemory`）**：结合每个 `AddressSpace` 的 `SoftTlbEntry` 缓存对用户虚拟地址范围进行校验与固定，实现安全的内核–用户态数据读写。
- **`device.rs`**：`DeviceMapping` 将 `MemoryType::Device` 的 MMIO 区间映射至内核空间；`UserDeviceMapping` 将设备 MMIO 区间委托映射至用户 `AddressSpace`。

## 内核堆、内核栈与缓冲区

- **内核堆（`heap.rs`）**：`HeapAllocator` 将小块分配交由 9 级 `SlabAllocator`（最小 16 字节，由内核页帧支撑）处理，大块分配则使用直接映射或虚拟映射页帧。`arch/src/allocator.rs` 将 `#[global_allocator]` 连接至 `MemoryManager::allocate_raw_heap` / `deallocate_raw_heap`。空闲 Slab 与内核栈可通过 `MemoryManager::reclaim_heap()` 回收。
- **内核栈（`stack.rs`）**：`KernelStack::new(16)` 在内核地址空间中分配 16 页栈空间及一个未映射的保护页，并缓存最多 24 个已释放栈以加速线程复用。
- **内存缓冲区（`buffer.rs`）**：`MemoryBuffer` 内联固定最多 4 个 `FrameAccessReference`（更大传输时回退至堆存储），使 `boot`、`ipc` 与 `syscall` 能够安全地跨物理页帧读写任意字节范围。
