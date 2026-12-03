// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

#[macro_export]
macro_rules! objects {
    ($consumer:ident) => {
        $consumer! {
            Task = 1 => [DUPLICATE, TRANSFER, WAIT, CREATE_THREAD, TERMINATE,
                MAP_MEMORY, INSTALL_HANDLE, READ_MEMORY, WRITE_MEMORY,
                SET_TRAP, FRAME_ALLOCATE, CREATE_TASK, CREATE_CHANNEL, CREATE_EVENT, CREATE_TIMER];
            Thread = 2 => [DUPLICATE, TRANSFER, WAIT, READ, TERMINATE, START, INTERRUPT, SET_STATE];
            FrameAllocation = 3 => [DUPLICATE, TRANSFER, READ, WRITE, MAP, EXECUTE, DMA_MAP];
            Channel = 4 => [DUPLICATE, TRANSFER, WAIT, READ, WRITE];
            Event = 5 => [DUPLICATE, TRANSFER, WAIT, SIGNAL];
            Timer = 6 => [DUPLICATE, TRANSFER, WRITE];
            Reply = 7 => [TRANSFER, WRITE];
            DeviceSet = 8 => [DUPLICATE, TRANSFER, READ, RESOURCE_SPLIT];
            Device = 9 => [DUPLICATE, TRANSFER, READ, MAP, DEVICE_CONTROL, IRQ_ACK, REVOKE];
            KernelLog = 10 => [DUPLICATE, TRANSFER, READ];
            DmaDomain = 11 => [DUPLICATE, TRANSFER, READ, DMA_MAP, DEVICE_CONTROL, REVOKE];
            TrapPort = 12 => [DUPLICATE, TRANSFER, WAIT, READ, SET_STATE];
            Port = 13 => [DUPLICATE, TRANSFER, WAIT, READ, WRITE];
            Call = 14 => [WAIT, READ, WRITE];
            Clock = 15 => [DUPLICATE, TRANSFER, READ];
            SystemInfo = 16 => [DUPLICATE, TRANSFER, READ];
            Entropy = 17 => [DUPLICATE, TRANSFER, READ];
            Restricted = 18 => [DUPLICATE, TRANSFER, READ, SET_STATE];
        }
    };
}

macro_rules! define_types {
    ($($kind:ident = $id:literal => [$($right:ident),*];)*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u64)]
        pub enum ObjectType {
            $(
                #[doc = concat!("Allowed rights: ", $("`", stringify!($right), "` ",)* ".")]
                $kind = $id,
            )*
        }

        impl ObjectType {
            pub const fn from_raw(raw: u64) -> Option<Self> {
                match raw { $($id => Some(Self::$kind),)* _ => None }
            }

            pub const fn supported_rights(self) -> crate::Rights {
                match self {
                    $(Self::$kind => crate::Rights::NONE$(.union(crate::Rights::$right))*,)*
                }
            }
        }
    };
}

objects!(define_types);
