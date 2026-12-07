# 内核日志与熵池

`kernel/src/logger/` 与 `kernel/src/random.rs` 提供了两个精简且自包含的内核基础服务：通过 `KernelLog` 暴露的非阻塞环形日志缓冲区，以及通过 `Entropy` 暴露的基于 ChaCha20 的伪随机数生成器。

## 内核日志

全局 `LOGGER`（`kernel/src/logger/mod.rs`）实现了 `log::Log`，并在启动时通过 `logger::init(max_level)` 注册。每条达到日志级别的 `log!` 记录都会同时进入两条独立路径：

1. **内存环形缓冲区（`Buffer`）**：将日志格式化为一个或多个 `abi::logger::Record` 帧并写入 64 KiB 环形缓冲区（`CAPACITY = 65536`）；在 `enable_timestamps` 注册时钟回调后附带单调纳秒时间戳。
2. **活跃输出槽（`Sink`）**：将 `log::Record` 转发给可选的 `&'static dyn Sink`（通过 `set_sink` 安装，并在 `remove_sink` 刷新后卸载）。`dispatch` 使用 `try_read()` 获取读锁，确保中断上下文或重入日志不会发生死锁。

### 环形缓冲区与记录格式

`Buffer`（`kernel/src/logger/buffer.rs`）在 64 KiB 的 `Ring` 中以 2 字节小端序长度前缀存放完整的可变长记录；空间不足时从 `head` 覆盖最旧的完整记录。写入使用 `try_lock()`，发生锁竞争时直接丢弃以避免阻塞。`sequence` 从 `1` 开始单调递增（上限 `u64::MAX - 1`）；读取端若发现序列号不连续，即表明期间存在被丢弃或被覆盖的记录。

过长的 `target` 或消息文本会按 UTF-8 字符边界（`floor_char_boundary`）拆分为多条记录，每条上限为 `MAX_RECORD_SIZE = 1024` 字节（`HEADER_SIZE = 32` 字节头部加负载）：

| 偏移 | 长度 | 字段 | 说明 |
|---|---|---|---|
| `0` | `8` | `sequence` | 从 1 开始的单调递增序列号 |
| `8` | `8` | `timestamp_ns` | 单调纳秒时间戳（当 `flags` 包含 `TIMESTAMP = 2` 时有效） |
| `16` | `4` | `level` | `Error = 1`、`Warn = 2`、`Info = 3`、`Debug = 4`、`Trace = 5` |
| `20` | `4` | `flags` | `TRUNCATED = 1`、`TIMESTAMP = 2` |
| `24` | `4` | `target_len` | UTF-8 `target` 字节长度 |
| `28` | `4` | `message_len` | UTF-8 `message` 字节长度 |
| `32` | `target_len + message_len` | payload | 依次存放 UTF-8 `target` 与 `message` 字节 |

### 用户态读取 `KernelLog`

持有 `KernelLog` 能力（`ObjectType::KernelLog`，`Rights::READ`）的用户程序可无损读取日志：

- **`KernelLog::READ(sequence, output_address, capacity)`**：拷贝第一条满足 `record.sequence >= sequence` 的保留记录（传入 `0` 从最早保留记录开始）并返回 `[bytes_written, 0]`。读取不会消费或移除记录。若无匹配记录则返回 `[0, 0]`；若 `capacity` 小于记录长度则返回 `BufferTooSmall` 与 `[required_bytes, 0]`；若缓冲区正被写入锁定则返回 `Busy`。
- **`INFO` 主题 `CAPACITY (16)`**：返回 `[65536, 0]`。

## 内核熵池

`kernel/src/random.rs` 实现了基于 ChaCha20 的流密码生成器，启动时通过 `random::initialize(seed: Option<&[u8; 32]>)` 从固件熵源一次性播种。若固件未提供 32 字节种子，生成器将保持未播种状态（`None`）而不会退化为可预测种子，调用方会收到 `InvalidState` 从而可转而使用硬件设备熵源。

播种后，`random::fill(output)` 在 `InterruptGuard` 保护下执行：
1. 生成 `output.len()` 字节密钥流写入目标缓冲区。
2. 紧接着再生成 32 字节密钥流，立即以 `(new_key, [0; 12])` 重置 `ChaCha20` 密钥（rekey）。

每次请求后立即更换密钥既提供了前向安全性（即使后续状态泄露也不会危及此前输出的随机数），又使每次密钥流远低于 ChaCha20 的计数器上限。

用户态通过 `Entropy` 能力（`ObjectType::Entropy`，`Rights::READ`）调用 `Entropy::GENERATE(output_address, length)` 获取随机字节。`kernel/src/syscall/entropy.rs` 会钉住用户缓冲区并按 256 字节分块写入，成功返回 `[0, 0]`（若中途发生地址错误，已完成的早期分块可能已写入缓冲区）。
