# I/O Resource Delegation

Arona delegates device hardware to user-space drivers rather than running device drivers inside the kernel.
`kernel/src/io/` discovers platform and PCI devices at boot, partitions them into mutually exclusive **grant groups**, and exposes MMIO regions, interrupt routes, and DMA domains through revocable capability objects (`DeviceSet`, `Device`, and `DmaDomain`).

## Device Discovery and Grant Groups

At boot, `DeviceSet::initialize(&HardwareInfo)` (`kernel/src/io/mod.rs`) populates the global device `REGISTRY` once:

1. **Platform and firmware devices**: Devices from `HardwareInfo` are registered; interrupt controllers, MSI controllers, CLINT timers, and non-power `syscon` nodes are marked `DeviceUsePolicy::KernelReserved`.
2. **PCI enumeration**: `pci::enumerate` (`kernel/src/io/pci/mod.rs`) maps each host bridge's ECAM space and accesses configuration registers through `hardware::mmio::access()`. It scans buses, assigns unconfigured bridge bus numbers, probes 32-bit and 64-bit BARs, allocates MMIO apertures, disables expansion ROMs and MSI/MSI-X, and freezes a 4 KiB read-only configuration snapshot per PCI function. Host-bridge DMA capabilities are inherited down the PCI hierarchy (`inherit_pci_dma`).
3. **Grant group assignment**: `assign_grant_groups` merges any devices that share an MMIO page envelope or an interrupt source into the same grant group. If any member of a group has `use_policy != UserAssignable` or unsupported DMA attributes, the entire group's `group` is cleared to `None` so user space cannot claim it.

User space receives a `DeviceSet` capability (`ObjectType::DeviceSet`) to enumerate devices via `INFO` (`NEXT_DEVICE`, `DEVICE`, `NAME`, `IDENTITY*`, `PROPERTY*`, `CONFIGURATION`) and claim exclusive ownership of a group with `DeviceSet::CLAIM_GROUP(group_id, rights)`.
Claiming a group allocates a `GrantToken` (tracking `credits` and `revoked`), enables PCI memory decoding for the group, and returns a `Device` handle (`ObjectType::Device`).
Attempting to claim an already-active group returns `Busy`.

## MMIO Mappings and Grant Revocation

`DeviceReference` (`kernel/src/io/reference.rs`) scopes all queries, mappings, and interrupt operations to the claimed grant group:

- **`Device::MAP(device_id, resource_index)`**: Verifies `device_id` belongs to the grant, computes the page envelope of the requested MMIO region, and installs a `UserDeviceMapping` into the calling `Task`'s `AddressSpace` (`&HeapArc<AddressSpace>`), returning `[start, length]`.
- **`Device::UNMAP(start)`**: Removes the user device mapping starting at `start`.
- **`Device::REVOKE` and automatic teardown**: Calling `Device::REVOKE` (or dropping the last `Device` handle when `credits` reaches `0`) atomically revokes the grant: it revokes all associated `DmaDomain`s, disables PCI memory space, masks and removes all bound interrupt routes, revokes every `UserDeviceMapping`, and marks `revoked = true`. When a `Task` exits, `io::release_space(&space)` also drops any `UserDeviceMapping`s belonging to that address space.

## Interrupt Routing

A driver with `Rights::DEVICE_CONTROL` binds a device interrupt to an `Event` via `Device::BIND(device_id, interrupt_index, event_handle, signal_mask)` (the `Event` must carry `Rights::SIGNAL`, and `signal_mask` must be nonzero).
`bind` enables PCI interrupts, unmasks the interrupt in `hardware::interrupt_controller()`, and installs `io::close_event` as the `Event`'s `close_hook` so closing the `Event` automatically masks and detaches the route.

```mermaid
sequenceDiagram
    participant HW as Hardware IRQ
    participant K as Kernel (io::dispatch_interrupt)
    participant Drv as User Driver

    HW->>K: External interrupt fires
    K->>K: Claim IRQ, mask source, complete claim
    K->>K: route.pending = true
    K->>Drv: event.signal(mask)
    Drv->>Drv: Service device via MMIO
    Drv->>K: Device::ACK(device_id, interrupt_index)
    K->>K: Unmask IRQ source, route.pending = false
```

Because the kernel masks the interrupt source upon delivery, the driver must call `Device::ACK` (requiring `Rights::IRQ_ACK`) after servicing the hardware to unmask the line.
`Device::UNBIND` masks and removes an interrupt route explicitly.

## DMA Domains

`Device::CREATE_DMA(device_id, rights)` (`kernel/src/io/dma.rs`) creates a `DmaDomain` (`ObjectType::DmaDomain`) in `DmaState::Quiesced` (at most one non-revoked domain per device).

### Coherent No-IOMMU DMA

Currently, Arona supports coherent DMA without hardware IOMMU translation (`info.isolation.is_none()` and `0 < address_bits <= 64`).
`DmaDomain::MAP(allocation, frame_offset, frame_count, direction)` requires `Rights::DMA_MAP` plus direction-dependent rights on the `Memory` handle:

| `DmaDirection` | Required `Memory` Rights | Frame Access |
|---|---|---|
| `ToDevice (1)` | `DMA_MAP \| READ` | `FrameAccess::Read` |
| `FromDevice (2)` | `DMA_MAP \| WRITE` | `FrameAccess::Write` |
| `Bidirectional (3)` | `DMA_MAP \| READ \| WRITE` | `FrameAccess::Write` |

The kernel verifies that the selected frames are physically contiguous and fit within the device's `dma_address_bits`, pins them with `ReferenceKind::Dma`, checks for overlapping bus ranges, issues `hardware::cpu().io_fence()`, and returns `[bus_address, length]` using identity bus addressing.

### DMA Lifecycle and Poisoning

```mermaid
stateDiagram-v2
    [*] --> Quiesced: "Device::CREATE_DMA"
    Quiesced --> Active: "DmaDomain::RESUME (mappings non-empty)"
    Active --> Quiesced: "DmaDomain::QUIESCE"
    Quiesced --> Revoked: "DmaDomain::REVOKE / Grant::revoke"
    Active --> Poisoned: "Drop or revoke while Active (halts CPU)"
```

- **`DmaDomain::RESUME`**: Requires at least one installed mapping; transitions `Quiesced -> Active`, issues `io_fence()`, and enables PCI Bus Master (`config.master(true)`) up the bridge hierarchy.
- **`DmaDomain::QUIESCE`**: Records the driver's guarantee that device DMA has stopped and in-flight transfers have completed; transitions `Active -> Quiesced`, clears PCI Bus Master when no sibling descendant is active, and issues `io_fence()`.
- **`DmaDomain::UNMAP` and `DmaDomain::REVOKE`**: Permitted only while `Quiesced` (`Busy` otherwise).
- **Poisoning**: Dropping an `Active` `DmaDomain` or revoking a `Device` grant while a `DmaDomain` is `Active` transitions the domain to `DmaState::Poisoned`, retains the pinned DMA frames so hardware cannot corrupt freed RAM, attempts to disable bus mastering, and halts the CPU (`hardware::cpu().halt()`).
