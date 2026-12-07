# Kernel Logging and Entropy

`kernel/src/logger/` and `kernel/src/random.rs` provide two small, self-contained kernel services: a non-blocking ring-buffered log facility exposed through `KernelLog`, and a ChaCha20-based pseudorandom generator exposed through `Entropy`.

## Kernel Logging

The global `LOGGER` (`kernel/src/logger/mod.rs`) implements `log::Log` and is registered at boot via `logger::init(max_level)`.
Every enabled `log!` event flows through two independent paths:

1. **In-memory ring buffer (`Buffer`)**: Formats the record into one or more `abi::logger::Record` frames and appends them to a 64 KiB circular buffer (`CAPACITY = 65536`), attaching a monotonic nanosecond timestamp once `enable_timestamps` is initialized.
2. **Active output `Sink`**: Forwards the `log::Record` to an optional `&'static dyn Sink` (installed with `set_sink` and flushed/detached with `remove_sink`). `dispatch` acquires the sink lock with `try_read()` so logging inside an interrupt handler or reentrant path never deadlocks.

### Ring Buffer and Record Format

`Buffer` (`kernel/src/logger/buffer.rs`) stores whole variable-length records in a 64 KiB `Ring`, each prefixed by a 2-byte little-endian length.
When free space is insufficient, the oldest complete records are evicted from `head`.
Writes use `try_lock()` and drop gracefully under contention, and `sequence` starts at `1` (increasing monotonically up to `u64::MAX - 1`); a gap in `sequence` observed by a reader indicates a dropped or overwritten record.

Long `target` strings or messages are split at UTF-8 character boundaries (`floor_char_boundary`) into multiple records, each capped at `MAX_RECORD_SIZE = 1024` bytes (`HEADER_SIZE = 32` bytes plus payload):

| Offset | Size | Field | Description |
|---|---|---|---|
| `0` | `8` | `sequence` | 1-based monotonic sequence number |
| `8` | `8` | `timestamp_ns` | Monotonic nanoseconds (valid if `TIMESTAMP = 2` is set in `flags`) |
| `16` | `4` | `level` | `Error = 1`, `Warn = 2`, `Info = 3`, `Debug = 4`, `Trace = 5` |
| `20` | `4` | `flags` | `TRUNCATED = 1`, `TIMESTAMP = 2` |
| `24` | `4` | `target_len` | Byte length of UTF-8 `target` |
| `28` | `4` | `message_len` | Byte length of UTF-8 `message` |
| `32` | `target_len + message_len` | payload | UTF-8 `target` bytes followed by UTF-8 `message` bytes |

### Reading `KernelLog` from User Space

User programs holding a `KernelLog` capability (`ObjectType::KernelLog`, `Rights::READ`) inspect logs non-destructively:

- **`KernelLog::READ(sequence, output_address, capacity)`**: Copies the first retained record with `record.sequence >= sequence` (passing `0` starts from the earliest retained record) and returns `[bytes_written, 0]`. Reading does not consume records. If no matching record exists, it returns `[0, 0]`; if `capacity` is smaller than the record, it returns `BufferTooSmall` with `[required_bytes, 0]`; if the ring lock is contended, it returns `Busy`.
- **`INFO` topic `CAPACITY (16)`**: Returns `[65536, 0]`.

## Kernel Entropy

`kernel/src/random.rs` implements a ChaCha20 stream generator seeded once at boot via `random::initialize(seed: Option<&[u8; 32]>)` from firmware entropy.
If firmware provides no 32-byte seed, the generator remains unseeded (`None`) rather than falling back to a predictable seed, so callers receive `InvalidState` and can obtain entropy from a hardware device driver instead.

When seeded, `random::fill(output)` executes under an `InterruptGuard`:
1. Generates `output.len()` keystream bytes into the destination slice.
2. Immediately generates 32 additional keystream bytes and rekeys the `ChaCha20` instance with `(new_key, [0; 12])`.

Rekeying after every request provides forward secrecy (limiting exposure if generator state is later compromised) and keeps each keystream well below ChaCha20's block counter limit.

User space accesses this facility through the `Entropy` capability (`ObjectType::Entropy`, `Rights::READ`) by calling `Entropy::GENERATE(output_address, length)`.
`kernel/src/syscall/entropy.rs` pins the user buffer and fills it in 256-byte chunks, returning `[0, 0]` on success (if a fault occurs mid-transfer, earlier chunks may already have been written).
