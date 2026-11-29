// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Static priority preemption and round-robin execution on user contexts.

use super::{BUSY, Fixture, wait_dead};
use abi::thread::{Scheduling, SchedulingPolicy};
use kernel::{hardware, thread};

pub(super) fn run() {
    let controller = thread::current().unwrap();
    let original = controller.scheduling();
    controller
        .set_scheduling(policy(SchedulingPolicy::Fifo, 255))
        .unwrap();
    let low = Fixture::new(42, BUSY);
    let high = Fixture::new(43, BUSY);
    low.thread
        .set_scheduling(policy(SchedulingPolicy::Fifo, 1))
        .unwrap();
    high.thread
        .set_scheduling(policy(SchedulingPolicy::Fifo, 2))
        .unwrap();
    low.thread.start().unwrap();
    high.thread.start().unwrap();
    pause();
    assert_eq!(low.thread.snapshot().cpu_ns, 0);
    let first = high.thread.snapshot().cpu_ns;
    assert!(first > 0);
    low.thread
        .set_scheduling(policy(SchedulingPolicy::Fifo, 3))
        .unwrap();
    pause();
    assert!(low.thread.snapshot().cpu_ns > 0);
    assert_eq!(high.thread.snapshot().cpu_ns, first);
    low.thread
        .set_scheduling(policy(SchedulingPolicy::RoundRobin, 2))
        .unwrap();
    high.thread
        .set_scheduling(policy(SchedulingPolicy::RoundRobin, 2))
        .unwrap();
    let before = [low.thread.snapshot().cpu_ns, high.thread.snapshot().cpu_ns];
    pause();
    pause();
    assert!(low.thread.snapshot().cpu_ns - before[0] >= 5_000_000);
    assert!(high.thread.snapshot().cpu_ns - before[1] >= 5_000_000);
    low.thread.terminate(19).unwrap();
    high.thread.terminate(19).unwrap();
    controller.set_scheduling(original).unwrap();
    for fixture in [low, high] {
        wait_dead(&fixture.thread);
        fixture.assert_exit(19);
    }
}

fn policy(policy: SchedulingPolicy, priority: u8) -> Scheduling {
    Scheduling {
        policy,
        priority,
        weight: 1024,
    }
}

fn pause() {
    thread::sleep_until(hardware::timer().now_ns().unwrap() + 30_000_000).unwrap();
}
