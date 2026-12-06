// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Build a sorted processor list, read timebase frequency, and query RISC-V ISA extensions from enabled CPU nodes.

use crate::{CpuInfo, hardware::info::MAX_CPUS};
use arrayvec::ArrayVec;

use super::{
    Dtb, Result,
    nodes::{Node, enabled, integer, property, registers},
};

fn cpus_parent<'a>(dtb: &Dtb<'a>) -> Result<Node<'a>> {
    let parent = dtb.root.child("cpus")?.ok_or("FDT is missing cpus")?;
    if !enabled(parent)? {
        return Err("FDT contains no enabled CPUs".into());
    }
    match (
        property::<u32>(parent, "#address-cells")?,
        property::<u32>(parent, "#size-cells")?,
    ) {
        (Some(1 | 2), Some(0)) => Ok(parent),
        _ => Err("unsupported CPU cell sizes".into()),
    }
}

pub(super) fn timebase_frequency(dtb: &Dtb<'_>) -> Result<Option<u64>> {
    let parent = cpus_parent(dtb)?;
    let frequency = integer(parent, "timebase-frequency")?;
    if frequency == Some(0) {
        return Err("timebase frequency is zero".into());
    }
    Ok(frequency)
}

pub(super) fn parse(
    dtb: &Dtb<'_>,
    output: &mut ArrayVec<CpuInfo, MAX_CPUS>,
) -> Result<Option<u64>> {
    output.clear();
    let parent = cpus_parent(dtb)?;
    for node in parent.children()? {
        let node = node?;
        if !enabled(node)? || property::<&str>(node, "device_type")? != Some("cpu") {
            continue;
        }
        let mut entries = registers(node)?.iter::<u64, u64>();
        let hardware_id = entries.next().ok_or("CPU has no hardware ID")??.address;
        if entries.next().is_some() {
            return Err("CPU has multiple hardware IDs".into());
        }
        output
            .try_push(CpuInfo { hardware_id })
            .map_err(|_| "too many CPUs")?;
    }
    if output.is_empty() {
        return Err("FDT contains no enabled CPUs".into());
    }
    let cpus = output.as_mut_slice();
    cpus.sort_unstable_by_key(|cpu| cpu.hardware_id);
    if cpus
        .windows(2)
        .any(|pair| pair[0].hardware_id == pair[1].hardware_id)
    {
        return Err("duplicate CPU hardware ID".into());
    }
    let frequency = integer(parent, "timebase-frequency")?;
    if frequency == Some(0) {
        return Err("timebase frequency is zero".into());
    }
    Ok(frequency)
}

// REFERENCE: https://www.kernel.org/doc/Documentation/devicetree/bindings/riscv/cpus.yaml
pub(super) fn riscv_has_extension(dtb: &Dtb<'_>, hartid: u64, extension: &str) -> Result<bool> {
    let parent = cpus_parent(dtb)?;
    for node in parent.children()? {
        let node = node?;
        if !enabled(node)? || property::<&str>(node, "device_type")? != Some("cpu") {
            continue;
        }
        let mut entries = registers(node)?.iter::<u64, u64>();
        let hardware_id = entries.next().ok_or("CPU has no hardware ID")??.address;
        if entries.next().is_some() {
            return Err("CPU has multiple hardware IDs".into());
        }
        if hardware_id != hartid {
            continue;
        }
        if let Some(list) = node.raw_property("riscv,isa-extensions")? {
            if list.value.last() != Some(&0) {
                return Err("unterminated riscv,isa-extensions property".into());
            }
            return Ok(list
                .value
                .split(|&byte| byte == 0)
                .filter(|item| !item.is_empty())
                .any(|item| item == extension.as_bytes()));
        }
        if let Some(isa) = property::<&str>(node, "riscv,isa")? {
            return Ok(isa_string_has_extension(isa, extension));
        }
        return Ok(false);
    }
    Err("CPU is missing from FDT".into())
}

fn isa_string_has_extension(isa: &str, extension: &str) -> bool {
    let mut parts = isa.split('_');
    let Some(base) = parts.next() else {
        return false;
    };
    if let [letter] = extension.as_bytes() {
        let letters = base
            .strip_prefix("rv64")
            .or_else(|| base.strip_prefix("rv32"))
            .unwrap_or("");
        return letters.bytes().any(|ch| {
            ch == *letter || (ch == b'g' && matches!(*letter, b'i' | b'm' | b'a' | b'f' | b'd'))
        });
    }
    parts.any(|item| item == extension)
}
