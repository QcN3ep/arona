# I/O 资源能力托管

Arona 不在内核中运行设备驱动，而是将设备硬件资源托管给用户态驱动程序。`kernel/src/io/` 在启动时发现平台与 PCI 设备，将其划分为互不重叠的**授权组（grant group）**，并通过可撤销的能力对象（`DeviceSet`、`Device` 与 `DmaDomain`）向用户态安全暴露 MMIO 区域、中断路由与 DMA 域。

## 设备发现与授权组

启动阶段，`DeviceSet::initialize(&HardwareInfo)`（`kernel/src/io/mod.rs`）一次性初始化全局设备注册表 `REGISTRY`：

1. **平台与固件设备**：登记 `HardwareInfo` 中的设备；中断控制器、MSI 控制器、CLINT 定时器以及非电源管理类 `syscon` 节点被标记为 `DeviceUsePolicy::KernelReserved`。
2. **PCI 枚举**：`pci::enumerate`（`kernel/src/io/pci/mod.rs`）映射每个主桥的 ECAM 配置空间，并通过 `hardware::mmio::access()` 读写配置寄存器。它扫描总线树、为未配置桥分配总线号、探测 32 位与 64 位 BAR、分配 MMIO 窗口、禁用扩展 ROM 与 MSI/MSI-X，并为每个 PCI 功能冻结一份 4 KiB 只读配置快照。主桥的 DMA 能力沿 PCI 层级向下继承（`inherit_pci_dma`）。
3. **授权组划分**：`assign_grant_groups` 将共享同一 MMIO 页包络或同一中断源的设备合并到同一个授权组。若组内任意成员的 `use_policy != UserAssignable` 或 DMA 属性不受支持，整组的 `group` 将被清为 `None`，禁止用户态申领。

用户态通过 `DeviceSet` 能力（`ObjectType::DeviceSet`）的 `INFO` 接口枚举设备（`NEXT_DEVICE`、`DEVICE`、`NAME`、`IDENTITY*`、`PROPERTY*`、`CONFIGURATION`），并调用 `DeviceSet::CLAIM_GROUP(group_id, rights)` 独占申领某个授权组。申领成功后，内核创建 `GrantToken`（记录 `credits` 与 `revoked` 状态）、为组内 PCI 设备开启内存空间解码，并返回一个 `Device` 句柄（`ObjectType::Device`）。重复申领活跃授权组返回 `Busy`。

## MMIO 映射与授权撤销

`DeviceReference`（`kernel/src/io/reference.rs`）将所有设备查询、映射与中断操作限定在已申领的授权组内：

- **`Device::MAP(device_id, resource_index)`**：校验 `device_id` 属于该授权组，计算目标 MMIO 区域的页包络，并在调用方 `Task` 的 `AddressSpace`（`&HeapArc<AddressSpace>`）中安装 `UserDeviceMapping`，返回 `[start, length]`。
- **`Device::UNMAP(start)`**：移除起始地址为 `start` 的用户态设备映射。
- **`Device::REVOKE` 与自动回收**：调用 `Device::REVOKE`（或最后一个 `Device` 句柄销毁导致 `credits` 归零）会原子撤销整个授权：撤销关联的所有 `DmaDomain`、关闭 PCI 内存解码、屏蔽并移除所有中断路由、撤销全部 `UserDeviceMapping` 并将 `revoked` 置为 `true`。当 `Task` 退出时，`io::release_space(&space)` 也会清理属于该地址空间的设备映射。

## 中断路由

持有 `Rights::DEVICE_CONTROL` 的驱动可通过 `Device::BIND(device_id, interrupt_index, event_handle, signal_mask)` 将设备中断绑定到 `Event`（要求 `Event` 具备 `Rights::SIGNAL` 且 `signal_mask` 非零）。`bind` 会开启 PCI 中断、在 `hardware::interrupt_controller()` 中取消屏蔽该中断，并将 `io::close_event` 注册为该 `Event` 的 `close_hook`，从而在驱动关闭事件句柄时自动屏蔽并卸载中断路由。

```mermaid
sequenceDiagram
    participant HW as 硬件中断
    participant K as 内核 (io::dispatch_interrupt)
    participant Drv as 用户态驱动

    HW->>K: 外部中断触发
    K->>K: 认领中断、屏蔽中断源并完成认领
    K->>K: route.pending = true
    K->>Drv: event.signal(mask)
    Drv->>Drv: 通过 MMIO 服务设备
    Drv->>K: Device::ACK(device_id, interrupt_index)
    K->>K: 取消屏蔽中断源，route.pending = false
```

由于内核在递交中断时会屏蔽中断源，驱动在完成硬件服务后必须调用 `Device::ACK`（需要 `Rights::IRQ_ACK`）重新使能该中断线。`Device::UNBIND` 用于显式屏蔽并移除中断路由。

## DMA 域

`Device::CREATE_DMA(device_id, rights)`（`kernel/src/io/dma.rs`）为指定设备创建一个处于 `DmaState::Quiesced` 状态的 `DmaDomain`（`ObjectType::DmaDomain`），每个设备至多存在一个未撤销的 DMA 域。

### 一致性无 IOMMU DMA

当前 Arona 支持无硬件 IOMMU 转换的一致性 DMA（要求 `info.isolation.is_none()` 且 `0 < address_bits <= 64`）。`DmaDomain::MAP(allocation, frame_offset, frame_count, direction)` 要求 `Rights::DMA_MAP` 以及与方向匹配的 `Memory` 句柄权限：

| `DmaDirection` | 所需 `Memory` 权限 | 页帧访问类型 |
|---|---|---|
| `ToDevice (1)` | `DMA_MAP \| READ` | `FrameAccess::Read` |
| `FromDevice (2)` | `DMA_MAP \| WRITE` | `FrameAccess::Write` |
| `Bidirectional (3)` | `DMA_MAP \| READ \| WRITE` | `FrameAccess::Write` |

内核校验所选页帧物理连续且落在设备的 `dma_address_bits` 寻址范围内，以 `ReferenceKind::Dma` 钉住页帧，检查总线地址区间无重叠，执行 `hardware::cpu().io_fence()`，并按恒等总线地址返回 `[bus_address, length]`。

### DMA 生命周期与毒化保护

```mermaid
stateDiagram-v2
    [*] --> Quiesced: "Device::CREATE_DMA"
    Quiesced --> Active: "DmaDomain::RESUME (至少存在一个映射)"
    Active --> Quiesced: "DmaDomain::QUIESCE"
    Quiesced --> Revoked: "DmaDomain::REVOKE / Grant::revoke"
    Active --> Poisoned: "Active 状态下丢弃或撤销 (CPU 停机)"
```

- **`DmaDomain::RESUME`**：要求至少存在一个已安装映射；将状态从 `Quiesced` 切为 `Active`，执行 `io_fence()` 并沿 PCI 桥层级向上开启 Bus Master（`config.master(true)`）。
- **`DmaDomain::QUIESCE`**：记录驱动对设备 DMA 已停止且在途传输已完成的声明；将状态切回 `Quiesced`，在无其他活跃子设备时关闭 Bus Master 并执行 `io_fence()`。
- **`DmaDomain::UNMAP` 与 `DmaDomain::REVOKE`**：仅允许在 `Quiesced` 状态下调用（否则返回 `Busy`）。
- **毒化（Poisoning）**：若在 `Active` 状态下直接丢弃 `DmaDomain` 或撤销 `Device` 授权，内核会将该域标记为 `DmaState::Poisoned`，保留已钉住的 DMA 页帧以防止硬件继续写入已释放内存，尝试关闭 Bus Master，并调用 `hardware::cpu().halt()` 使 CPU 停机。
