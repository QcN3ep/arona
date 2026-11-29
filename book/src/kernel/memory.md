# Kernel Memory Management

When establishing a block of memory for a program, the kernel first allocates physical page frames, then maps them into virtual addresses; allocation and mapping each hold resources, and the page frames are reclaimed only after the last reference is released.
`kernel::memory` organizes physical allocation, address spaces, the RAM direct map, and the kernel heap around this lifetime.
The public entry point is the global `MemoryManager`, accessed via `memory::manager()`; page table hardware operations are performed through the MMU interface.

## Addresses and Physical Regions

`PhysRange` and `VirtRange` describe physical and virtual byte ranges respectively, using the half-open interval `[start, end)`.
The page size `PAGE_SIZE` is 4096 bytes.
The boot memory map classifies these ranges by purpose:

| State | Meaning |
|---|---|
| `Available` | Can be included in the page frame allocator |
| `BootReserved` | Range reserved during boot |
| `Reserved` | Permanently reserved |
| `NoMap` | Permanently reserved and mappings are prohibited |

The memory map holds at most 256 split regions.
A reservation covers the full envelope of the corresponding pages; available ranges are managed in whole pages.

## Page Frame Identity, Allocation, and References

| Type | What it expresses |
|---|---|
| `Frame` | An aligned physical page frame address, copyable |
| `FrameAllocation` | Ownership of one allocation, may contain multiple page frames |
| `FrameAllocationReference` | A live reference to the entire allocation |
| `FrameAccessReference` | Read, write, or execute access to a particular page frame |
| `ReservedRangeReference` | A reference to a reserved physical range |

`FrameAllocation::frames()` yields `Frame` identities in order.
The addresses obtained from iteration locate page frames; the allocation itself is held by `FrameAllocation` and its references.
An allocation record also contains a `FrameOwner`, a `FramePurpose`, and mapping, DMA, and temporary reference counts.

The allocator maintains separate free page frame pools for Kernel and User.
At initialization, 32 MiB is reserved for kernel allocations. The kernel can borrow additional free user frames; borrowed frames return to the user pool when released.
Within each pool, free page frames are grouped into buddy blocks per managed physical region and block order.
A block of order `n` covers `2^n` physically contiguous page frames aligned to its size.
Allocation splits a block into smaller orders, and release merges a block with its buddy when both are free, so contiguous blocks form again after fragmentation.
`MemoryManager::allocate` returns an allocation of the requested page frames, which may be at different physical locations.
The virtual mapping arranges them in a contiguous virtual range in iteration order.
`MemoryManager::allocate_contiguous` returns a power-of-two block of physically contiguous, naturally aligned page frames, and accepts an explicit power-of-two alignment no smaller than the page size.
Both entry points zero every allocated page frame before returning successfully.

Allocator metadata itself resides in dedicated physical page frames.
`ManagedRegion` describes a managed region, `FrameMetadata` manages record and free-list storage, and `FrameRecord` stores information about a single page frame and the allocation it belongs to.
Each managed region owns a metadata page holding the buddy free-list heads for both pools and every order.
`MemoryStats` separately reports the total, free, reserved page frame, and metadata page frame counts for the two pools.

For example, after a program allocates two page frames and establishes a mapping, it can close the allocation handle and continue to access the data through the mapping.
The mapping reference holds the entire allocation; after the mapping is revoked and the last reference is released, the page frames return to their original pool.

## Address Spaces and Mapping Records

`AddressSpace` holds a page table and a mapping index.
A user address space has an explicit user boundary; the kernel address space manages the high-half range.
User page tables share the kernel branch and retain a reference relationship to the kernel page table.

A mapping entry point accepts a `&FrameAllocation` or a `FrameAllocationReference`, along with the range of page frames within the allocation and `MappingOptions`.
`map` chooses a virtual address automatically; `map_at` uses a specified range.
Options include access permissions, maximum permissions, and address alignment requirements.

The mapping index uses an AVL tree, sorted by range start address. A base-page extent groups physically contiguous pages from one allocation with the same attributes, maximum rights, and generation, stopping at the hardware leaf-table boundary. Large mappings retain one record per huge leaf.
The index is used to check for overlaps, find free ranges, query mappings, and handle range splitting. Mapping installation retains the new node location while preparing its leaf and access references, and completes a batch by traversing its records in address order.
Mapping changes also carry a generation, by which internal owners identify the mappings they established.

| Operation | Behavior |
|---|---|
| `map`, `map_at` | Establish the association between backing page frames and a virtual range |
| `reserve`, `reserve_at` | Occupy a virtual address range |
| `unreserve` | Release a reserved range |
| `unmap` | Revoke a mapping and release the mapping reference |
| `protect` | Modify mapping permissions within the maximum permissions |
| `query`, `query_next` | Query the mapping containing a given address or following it |
| `translate` | Query the virtual-to-physical translation in the current address space |

Mapping metadata grows with available kernel memory; there is no global limit measured in mapped base pages.
For example, when unmapping only the pages in the middle of a range, the remaining mapped ranges on either side become independent records.
The kernel reserves the at most two boundary records needed for splitting before modification. A failed reservation changes no extents or mappings; a later failure restores the original boundaries without allocation.
Page table edits are performed through the `PageTable` internal to the memory module; the public mapping entry points are maintained uniformly by `AddressSpace`.

### Address Space Tags and TLB Invalidation

Each user page table owns a `TlbTag` containing a hardware ASID and allocation generation.
The architecture probes ASID support on its first root switch and allocates nonzero ASIDs locally; ASID zero is reserved for untagged kernel roots.
Switching back to a tag in the current generation retains its cached translations without a TLB flush.
Exhausting ASIDs advances the generation and flushes old translations before reusing identifiers; hardware without ASIDs falls back to flushing on each root switch.

Page table edits invalidate the target tag even while another root is active.
Small base-page edits invalidate individual pages; large ranges, huge leaves, and detached branches invalidate the target address space. New valid leaves also invalidate cached faults: RISC-V permits caching invalid page table entries.
Unused tags and tags from older generations require no hardware invalidation when ASIDs are supported.
Permanent, owned, device, and direct-map kernel leaves with accessible permissions are global, while user leaves, no-access leaves, and the temporary physical access window are not global.
Shared kernel mapping changes include global translations in their invalidation.
These operations are local to the boot processor; cross-processor invalidation remains unsupported.

### Large Page Mappings

`map_huge` and `map_huge_at` establish large leaf mappings in addition to the base-page entry points.
The supported leaf size is 2 MiB: a level-1 entry with nine page table index bits and 4 KiB base pages.
Both supported architectures use this form; Sv39 marks a level-1 leaf with read, write, or execute permission bits, while the LoongArch entry carries the huge-page bit at the same level.
The source allocation must be physically contiguous and 2 MiB aligned, which `allocate_contiguous` can provide, and the frame offset and count must be multiples of 512 frames.
Virtual addresses chosen by `map_huge` are 2 MiB aligned, and `map_huge_at` rejects an unaligned address.

A large leaf may also be installed with no access, for example for the part of a file-backed mapping beyond the end of the file.
The mapping record owns the frame reference and the encoder marks the leaf so that any access faults.
Sv39 clears the valid bit while keeping the physical page number and sets the dirty bit as a software marker; because hardware ignores the remaining bits when valid is clear, the entry cannot be mistaken for a page table pointer, and the dirty bit identifies the no-access leaf when decoding.
LoongArch64 keeps the entry present and the huge bit set, but requests both no-read and no-execute access.
Unmapping a no-access leaf releases its frame reference through the same path as an accessible mapping.

A large mapping is represented as one mapping record per 2 MiB leaf.
Mapping and unmapping account for every backing page frame.
`unmap` and `protect` require complete large leaves and validate the range before changing it.
`query`, `translate`, and pinned user memory account for the offset inside a large leaf.
Large leaves may be executable when the mapping options allow execute access and the architecture encoder supports it at that level.
Large leaves are not created for kernel device or direct-map ranges.

## Permissions and Aliases

The same physical page frame may appear in both a user mapping and the kernel direct map.
Mappings support read-only, read-write, read-execute, read-write-execute, execute-only, and no-access permissions.
User data frames may have writable and executable aliases. Kernel frames retain exclusive write or execute access, and DMA writers cannot share executable frames.
The memory manager prepares direct-map write permissions when acquiring a write or execute reference.
It synchronizes instruction access when enabling execution or writing executable frames through the kernel.

`protect` establishes a modification record for the entire mapping, then commits the page table and access reference changes.
Mapping establishment and permission modification save intermediate state and roll back on failure, returning a `MemoryError`. Each extent retains the original page-table walk, contiguous backing description, completed access count, and per-frame direct-map permission bitmap. Physical frame references and W^X accounting remain per frame; extent boundaries do not imply that only one reference is held.
User memory reads and writes use access objects with pinned backing page frames, so a system call retains the needed references during a cross-page access.

## RAM Direct Map and Device Mappings

The RAM direct map establishes a kernel virtual access path for managed RAM.
It uses the final page tables and is shared with the kernel portion of user page tables along with the kernel mappings.
The memory manager reads and writes page frames through this path, for example to zero newly allocated memory or copy program segments.
The allocator retains the committed direct-map writable bit in each managed frame record, across allocation, recycling, and boot-page reclamation. Unchanged permission requests skip page table walks; changes update the bit only after the PTE and global TLB invalidation succeed. Permanently reserved RAM remains read-only and has no allocator record. The boot-time physical access window is also retained for low-level operations.

Device MMIO is managed separately through `DeviceMapping` and user device mappings.
Device ranges, memory attributes, and resource authorization are checked by the device module.
Both kinds of mapping occupy virtual ranges; their backing resources are held by page frame allocations and device authorization respectively.

## Kernel Heap

`HeapAllocator` obtains memory from the Kernel page frame pool and establishes mappings in the kernel address space.
Objects up to 4096 bytes use 9 size classes divided by powers of 2, starting at 16 bytes.
Larger objects or those requiring alignment greater than a page use dedicated allocations.
The occupancy state of small objects is recorded in bitmaps.

Allocation results enter kernel data structures through ownership types:

| Type | Purpose |
|---|---|
| `HeapAllocation` | Holds a block of heap memory satisfying a `Layout` |
| `HeapBox<T>` | Owns a heap object |
| `HeapArc<T>` | Holds a heap object with shared ownership |

`allocate_pinned` can obtain a heap object at a fixed location.
When small objects are allocated repeatedly, free slabs remain cached for reuse by objects of the same class.
`reclaim_heap` reclaims free caches and returns the number of page frames returned.
`HeapStats` provides heap usage and cache statistics.

Kernel thread stacks use `KernelStack` to hold page frames and a mapping, with a guard page established beside the stack.
A stack is released by the scheduling path only after the corresponding execution context has left it.
Up to 24 idle sixteen-page stacks retain their privileged mappings and unmapped guards for reuse without clearing, remapping, or invalidating translations.
Cached contents remain inaccessible to user programs. Other stack sizes release their mappings immediately.
`reclaim_heap` drains idle stack mappings before reclaiming free heap slabs; reclamation runs explicitly outside allocation locks.
