// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

mod restricted;

use kernel::memory;

pub fn run() {
    let manager = memory::manager();
    manager.reclaim_heap();
    let before = manager.stats();
    let heap = manager.heap_stats();
    crate::run_thread(|_| {
        restricted::verify();
        0
    });
    manager.reclaim_heap();
    assert_eq!(manager.stats(), before);
    assert_eq!(manager.heap_stats(), heap);
}
