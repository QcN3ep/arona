# Core System Services

Arona structures system functionality as isolated user-space `Task`s that communicate over typed IPC channels and hold only the kernel capabilities their role requires.
Three core services—`init`, `devmgr`, and `logger`—bootstrap the user-space environment, drive hardware devices, and collect system diagnostics.

## Service Bootstrapping and Supervision (`init`)

`arona-init` (`init`) is the first user-space program started by the kernel.
Its bootstrap channel delivers five foundational handles:
1. The boot archive (`ObjectType::Memory` frames and byte length).
2. `DeviceSet` (hardware device catalog).
3. `KernelLog` (read-only access to the kernel log ring).
4. `SystemInfo` (CPU and system statistics).
5. `Entropy` (kernel entropy source).

`init` parses its own `/bin/init` ELF image as a loader template (`program::Loader`) and brings up the system in dependency order:

```
  kernel ──(bootstrap handles)──▶ init
                                   ├──▶ fs      (mounts boot archive, /tmp, /dev/shm, /dev/hugepages)
                                   ├──▶ devmgr  (probes DeviceSet, starts driver workers)
                                   ├──▶ [optional] mounts first block disk at /var
                                   ├──▶ logger  (drains KernelLog + user logs -> UART & /var)
                                   ├──▶ net     (lwIP stack, seeded from RNG or Entropy)
                                   └──▶ linux   (guest ELF loader & syscall monitor)
```

Each service is launched in a separate `Task` with attenuated `Rights`—for example, `fs` and `devmgr` receive `Rights::CREATE_PORT`, while `linux` receives `Rights::MANAGE_RESTRICTED`, `Rights::CREATE_TASK`, and `Rights::CREATE_PORT`.

Once core services are ready, `init` reads `/etc/init.toml` and supervises configured programs (`Program` entries specifying `executor`, `path`, `args`, `env`, `terminal`, `restart` policy, and optional `mount` permission) as well as configured `power` actions (`shutdown` or `reboot` on `ready` or `programs-finished`).

## Device Management (`devmgr`)

`arona-devmgr` (`devmgr`) owns user-space device discovery and hardware drivers.
At startup, it receives `DeviceSet` with `Rights::READ | Rights::RESOURCE_SPLIT`, enumerates hardware entries (`DeviceDescription`), and claims individual `Device` handles alongside `DmaDomain` objects where DMA is required (see [I/O Resource Delegation](../kernel/io.md)).

For each supported device, `devmgr` spawns a dedicated driver worker thread:
- **Console / Serial**: UART drivers (`devmgr::uart`) supporting input/output sessions.
- **Storage**: VirtIO-blk (MMIO and PCI) block drivers (`devmgr::block`) and MBR partition parsing (`devmgr::mbr`).
- **Networking**: VirtIO-net drivers (`devmgr::net`).
- **Platform & Entropy**: VirtIO-rng (`devmgr::rng`), RTC (`devmgr::rtc`), and system power/reset (`devmgr::power`).

Clients interact with `devmgr` in two stages:
1. Query the `devmgr` control channel (`devmgr::device`) to enumerate discovered devices by `DriverKind` or open a device session.
2. Communicate directly with the driver worker over the returned session channel (`devmgr::block::Session`, `devmgr::uart::Session`, etc.), using shared `ObjectType::Memory` frames for bulk I/O.

## System Logging (`logger`)

`arona-logger` (`logger`) unifies kernel and user-space logging.
It exposes two interfaces:
- **`logger::Client` & `log::Log` Facade**: Native services call `logger::init` to register a global `log::Log` backend that formats and submits `runtime::logger::Record` messages over IPC.
- **`logger::Control`**: Allows `init` to start, flush, and manage log output.

Inside the service, `logger` drains records from both its IPC client channel and the kernel's `KernelLog` handle, formats them, writes them to the `devmgr` UART output session, retains a 1 MiB in-memory ring buffer, and—when `init` mounted a block device at `/var`—persists log records to a file opened through `fs`.

For storage and networking services, see [Storage and Networking Services](storage-net.md).
