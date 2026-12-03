// SPDX-License-Identifier: MPL-2.0 OR GPL-3.0-or-later

//! Initial user stack construction with a guard page and demand-paged allowance.

use alloc::{rc::Rc, vec::Vec};
use runtime::{Rights, memory::Permissions};

use crate::{
    Error,
    elf::{Image, PAGE_SIZE},
    memory::{AddressSpace, Origin, VmaKind},
    protocol::Arguments,
};

/// Initial virtual reservation; demand faults extend it up to the process limit.
pub(crate) const INITIAL_ALLOWANCE: usize = 8 * 1024 * 1024;
const INITIAL_WARM_PAGES: usize = 4;

// REFERENCE: https://refspecs.linuxfoundation.org/elf/gabi4+/ch5.pheader.html
pub(crate) fn build(
    space: &AddressSpace,
    image: &Image<'_>,
    interpreter_base: usize,
    arguments: &Arguments,
    random: Option<&[u8; 16]>,
    stack: usize,
    vdso: Option<&crate::vdso::Vdso>,
) -> Result<usize, Error> {
    let (phdr, top) = load_headers(space, image, &arguments.path)?;
    let (top, vdso_base) = map_vdso(space, top, vdso)?;
    let auxv = auxiliary(image, phdr, interpreter_base);
    let strings = core::iter::once(&arguments.path)
        .chain(&arguments.argv)
        .chain(&arguments.envp);
    let string_size = string_size(strings.clone())?;
    let words = arguments
        .argv
        .len()
        .checked_add(arguments.envp.len())
        .and_then(|size| size.checked_add(3 + (auxv.len() + 4) * 2))
        .and_then(|size| size.checked_mul(8))
        .ok_or(Error::InvalidRequest)?;
    let payload = string_size
        .checked_add(words)
        .and_then(|size| size.checked_add(31))
        .ok_or(Error::InvalidRequest)?;
    space.set_stack_limit(stack);
    let length = stack
        .min(INITIAL_ALLOWANCE)
        .checked_add(payload)
        .and_then(|size| size.checked_next_multiple_of(PAGE_SIZE))
        .ok_or(Error::InvalidRequest)?;
    let reserved = length.checked_add(PAGE_SIZE).ok_or(Error::InvalidRequest)?;
    let guard_start = top.checked_sub(reserved).ok_or(Error::InvalidRequest)?;
    let base = guard_start + PAGE_SIZE;
    space.add_guard(guard_start..base)?;

    let init_len = payload
        .checked_next_multiple_of(PAGE_SIZE)
        .ok_or(Error::InvalidRequest)?
        .max(INITIAL_WARM_PAGES * PAGE_SIZE)
        .min(length);
    let init_offset = length - init_len;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(init_len)
        .map_err(|_| Error::NoMemory)?;
    bytes.resize(init_len, 0);

    let sp_rel = serialize_stack(
        &mut bytes,
        StackLayout {
            base,
            length,
            init_offset,
        },
        arguments,
        &auxv,
        random,
        vdso_base,
    );
    let count = (init_len / PAGE_SIZE) as u64;
    let mut frames = space.allocate(count, Rights::READ_WRITE | Rights::MAP | Rights::EXECUTE)?;
    frames.write(sp_rel - init_offset, &bytes[sp_rel - init_offset..])?;
    space.map_stack(base..top, base + init_offset, frames)?;
    space.set_stack_top(top, payload);
    Ok(base + sp_rel)
}

struct StackLayout {
    base: usize,
    length: usize,
    init_offset: usize,
}

fn map_vdso(
    space: &AddressSpace,
    top: usize,
    vdso: Option<&crate::vdso::Vdso>,
) -> Result<(usize, Option<usize>), Error> {
    let Some(vdso) = vdso else {
        return Ok((top, None));
    };
    let base = top
        .checked_sub(2 * PAGE_SIZE)
        .ok_or(Error::InvalidRequest)?;
    space.map_frames(
        vdso.code(),
        0,
        1,
        base,
        Permissions::ReadExecute,
        VmaKind::File,
        Some(Rc::new(Origin::Vdso)),
        0,
    )?;
    space.map_frames(
        vdso.data(),
        0,
        1,
        base + PAGE_SIZE,
        Permissions::ReadOnly,
        VmaKind::File,
        Some(Rc::new(Origin::Vvar)),
        0,
    )?;
    Ok((base, Some(base)))
}

fn serialize_stack(
    bytes: &mut [u8],
    layout: StackLayout,
    arguments: &Arguments,
    auxv: &[(usize, usize); 7],
    random: Option<&[u8; 16]>,
    vdso_base: Option<usize>,
) -> usize {
    let StackLayout {
        base,
        length,
        init_offset,
    } = layout;
    let mut cursor = length;
    let random_address = if let Some(random) = random {
        cursor -= 16;
        let rel = cursor - init_offset;
        bytes[rel..rel + 16].copy_from_slice(random);
        Some(base + cursor)
    } else {
        None
    };
    let strings = core::iter::once(&arguments.path)
        .chain(&arguments.argv)
        .chain(&arguments.envp);
    let pointers: Vec<_> = strings
        .map(|string| {
            cursor -= string.len() + 1;
            let rel = cursor - init_offset;
            bytes[rel..rel + string.len()].copy_from_slice(string);
            base + cursor
        })
        .collect();
    let mut values = Vec::new();
    values.push(arguments.argv.len());
    values.extend_from_slice(&pointers[1..1 + arguments.argv.len()]);
    values.push(0);
    values.extend_from_slice(&pointers[1 + arguments.argv.len()..]);
    values.push(0);
    for &(kind, value) in auxv {
        values.extend_from_slice(&[kind, value]);
    }
    if let Some(address) = random_address {
        values.extend_from_slice(&[25, address]);
    }
    if let Some(vdso) = vdso_base {
        values.extend_from_slice(&[33, vdso]);
    }
    values.extend_from_slice(&[31, pointers[0], 0, 0]);
    let sp_rel = (cursor - values.len() * 8) & !15;
    let buf_start = sp_rel - init_offset;
    for (chunk, value) in bytes[buf_start..]
        .as_chunks_mut::<8>()
        .0
        .iter_mut()
        .zip(values)
    {
        chunk.copy_from_slice(&(value as u64).to_le_bytes());
    }
    sp_rel
}

fn load_headers(
    space: &AddressSpace,
    image: &Image<'_>,
    program: &[u8],
) -> Result<(usize, usize), Error> {
    let top = space.bounds().end;
    Ok(if let Some(address) = image.phdr {
        (address, top)
    } else {
        let count = image.headers.len().div_ceil(PAGE_SIZE) as u64;
        let address = top
            .checked_sub(count as usize * PAGE_SIZE)
            .ok_or(Error::InvalidRequest)?;
        let mut frames = space.allocate(count, Rights::READ_WRITE | Rights::MAP)?;
        frames.write(0, image.headers)?;
        space.map_frames(
            Rc::new(frames),
            0,
            count,
            address,
            Permissions::ReadOnly,
            VmaKind::File,
            Some(Rc::new(Origin::File(Rc::new(program.to_vec())))),
            image.headers_offset as u64,
        )?;
        (address, address)
    })
}

fn auxiliary(image: &Image<'_>, phdr: usize, interpreter_base: usize) -> [(usize, usize); 7] {
    [
        (3, phdr),
        (4, 56),
        (5, image.headers.len() / 56),
        (6, PAGE_SIZE),
        (7, interpreter_base),
        (8, 0),
        (9, image.entry),
    ]
}

fn string_size<'a>(mut strings: impl Iterator<Item = &'a Vec<u8>>) -> Result<usize, Error> {
    strings
        .try_fold(0usize, |size, string| {
            size.checked_add(string.len())?.checked_add(1)
        })
        .ok_or(Error::InvalidRequest)
}
