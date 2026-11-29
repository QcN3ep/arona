// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

/// Additional authority required by TERMINATE when requesting a final Snapshot.
pub const TERMINATE_SNAPSHOT_RIGHTS: crate::Rights = crate::Rights::READ_WAIT;

pub const MAX_SPAWN_WORDS: usize = 2;

/// A little-endian u32 store made before thread execution, restored if spawning fails.
#[derive(Clone, Copy, Debug)]
pub struct SpawnWord {
    pub task: crate::Handle,
    pub address: u64,
    pub value: u32,
    pub required: bool,
}

impl SpawnWord {
    pub const SIZE: usize = 32;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.task.raw(),
            self.address,
            u64::from(self.value),
            u64::from(self.required),
        ]) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self, crate::Error> {
        let words: [u64; 4] =
            core::array::from_fn(|index| u64::from_le_bytes(bytes.as_chunks::<8>().0[index]));
        if words[3] > 1 {
            return Err(crate::Error::InvalidArgument);
        }
        Ok(Self {
            task: crate::Handle::from_raw(words[0]),
            address: words[1],
            value: u32::try_from(words[2]).map_err(|_| crate::Error::InvalidArgument)?,
            required: words[3] != 0,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UserEntry {
    pub pc: u64,
    pub stack_pointer: u64,
    pub thread_pointer: u64,
    pub argument: u64,
}
impl UserEntry {
    pub const SIZE: usize = 32;
    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.pc,
            self.stack_pointer,
            self.thread_pointer,
            self.argument,
        ]) {
            chunk.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }
    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        let word =
            |index: usize| u64::from_le_bytes(bytes[index * 8..index * 8 + 8].try_into().unwrap());
        Self {
            pc: word(0),
            stack_pointer: word(1),
            thread_pointer: word(2),
            argument: word(3),
        }
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u64)]
pub enum Lifecycle {
    Live = 0,
    Exited = 1,
}

/// One lifecycle and CPU-time observation. Exited threads have completed resource cleanup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Snapshot {
    pub lifecycle: Lifecycle,
    pub status: u64,
    pub cpu_ns: u64,
}

impl Snapshot {
    pub const SIZE: usize = 24;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        for (chunk, word) in bytes.as_chunks_mut::<8>().0.iter_mut().zip([
            self.lifecycle as u64,
            self.status,
            self.cpu_ns,
        ]) {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Option<Self> {
        let words = bytes.as_chunks::<8>().0;
        let status = u64::from_le_bytes(words[1]);
        let lifecycle = match u64::from_le_bytes(words[0]) {
            0 if status == 0 => Lifecycle::Live,
            1 => Lifecycle::Exited,
            _ => return None,
        };
        Some(Self {
            lifecycle,
            status,
            cpu_ns: u64::from_le_bytes(words[2]),
        })
    }
}

/// Native scheduling classes; real-time priorities precede fair threads.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum SchedulingPolicy {
    Fair = 0,
    Fifo = 1,
    RoundRobin = 2,
}

/// A fair CPU weight or a static real-time priority.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scheduling {
    pub policy: SchedulingPolicy,
    pub priority: u8,
    pub weight: u32,
}

/// CPU time granted to one round-robin turn.
pub const ROUND_ROBIN_QUANTUM_NS: u64 = 10_000_000;

impl Scheduling {
    pub const fn fair(weight: u32) -> Self {
        Self {
            policy: SchedulingPolicy::Fair,
            priority: 0,
            weight,
        }
    }

    pub fn encode(self) -> u64 {
        u64::from(self.weight) | (u64::from(self.priority) << 32) | ((self.policy as u64) << 40)
    }

    pub fn decode(word: u64) -> Result<Self, crate::Error> {
        let policy = match word >> 40 {
            0 => SchedulingPolicy::Fair,
            1 => SchedulingPolicy::Fifo,
            2 => SchedulingPolicy::RoundRobin,
            _ => return Err(crate::Error::InvalidArgument),
        };
        let priority = (word >> 32) as u8;
        let weight = word as u32;
        if weight == 0 || (priority == 0) != (policy == SchedulingPolicy::Fair) {
            return Err(crate::Error::InvalidArgument);
        }
        Ok(Self {
            policy,
            priority,
            weight,
        })
    }
}

/// Combined creation and start request. Register groups use register::WriteRequest.
/// Weight must fit in a nonzero u32; handle rights must be supported by Thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SpawnThread {
    pub entry: UserEntry,
    pub rights: crate::Rights,
    pub scheduling: Scheduling,
    pub groups_address: u64,
    pub groups_count: u64,
}

impl SpawnThread {
    pub const SIZE: usize = 64;

    pub fn encode(self) -> [u8; Self::SIZE] {
        let mut bytes = [0; Self::SIZE];
        bytes[..UserEntry::SIZE].copy_from_slice(&self.entry.encode());
        for (chunk, word) in bytes[UserEntry::SIZE..]
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip([
                self.rights.bits(),
                self.scheduling.encode(),
                self.groups_address,
                self.groups_count,
            ])
        {
            *chunk = word.to_le_bytes();
        }
        bytes
    }

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self, crate::Error> {
        let words: [u64; 4] = core::array::from_fn(|i| {
            u64::from_le_bytes(bytes[UserEntry::SIZE..].as_chunks::<8>().0[i])
        });
        let rights = crate::Rights::from_bits(words[0])
            .filter(|rights| {
                crate::ObjectType::Thread
                    .supported_rights()
                    .contains(*rights)
            })
            .ok_or(crate::Error::InvalidArgument)?;
        let scheduling = Scheduling::decode(words[1])?;
        Ok(Self {
            entry: UserEntry::decode(bytes[..UserEntry::SIZE].try_into().unwrap()),
            rights,
            scheduling,
            groups_address: words[2],
            groups_count: words[3],
        })
    }
}
