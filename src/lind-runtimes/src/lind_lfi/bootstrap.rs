//! Load a verified static PIE and build its Linux startup stack through 3i.

use super::{LFIBox, LFIBoxInfo, STACK_SIZE, lfi_box_copyto_checked};
use ::lind_if::{CageId, Errno, LindError, LindResult};
use goblin::elf::{
    Elf,
    program_header::{PF_R, PF_W, PF_X, PT_LOAD},
};
use std::ffi::CString;
use sysdefs::constants::fs_const::MAP_RUNTIME;
use sysdefs::constants::syscall_const::{MMAP_SYSCALL, MPROTECT_SYSCALL};


// ###################### helpers #####################
fn errno(result: i64) -> LindError {
    let code = result.checked_neg().and_then(|v| i32::try_from(v).ok());
    LindError::Other(
        code.and_then(|v| Errno::from_discriminant(v).ok())
            .unwrap_or(Errno::EIO),
    )
}

fn call(cage: CageId, number: i32, args: [u64; 6]) -> LindResult<u64> {
    let result = threei::make_syscall(
        cage,
        number as u64,
        0,
        cage,
        args[0],
        cage,
        args[1],
        cage,
        args[2],
        cage,
        args[3],
        cage,
        args[4],
        cage,
        args[5],
        cage,
    );
    if result < 0 {
        Err(errno(result))
    } else {
        Ok(result as u64)
    }
}

pub(super) fn map(cage: CageId, address: usize, length: usize, fixed: bool) -> LindResult<usize> {
    let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | if fixed { libc::MAP_FIXED } else { 0 };
    let result = call(
        cage,
        MMAP_SYSCALL,
        [
            address as u64,
            length as u64,
            (libc::PROT_READ | libc::PROT_WRITE) as u64,
            flags as u64,
            u64::MAX,
            0,
        ],
    )? as usize;
    if fixed && result != address {
        eprintln!("[lind-lfi] fixed bootstrap mapping returned {result:#x}, expected {address:#x}");
        return Err(LindError::Other(Errno::EIO));
    }
    Ok(result)
}

pub(super) fn guard(cage: CageId, address: usize, length: usize) -> LindResult<()> {
    let result = call(
        cage,
        MMAP_SYSCALL,
        [
            address as u64,
            length as u64,
            libc::PROT_NONE as u64,
            (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | MAP_RUNTIME as i32)
                as u64,
            u64::MAX,
            0,
        ],
    )?;
    if result != address as u64 {
        return Err(LindError::Other(Errno::EIO));
    }
    Ok(())
}

fn protect(cage: CageId, address: usize, length: usize, prot: i32) -> LindResult<()> {
    call(
        cage,
        MPROTECT_SYSCALL,
        [address as u64, length as u64, prot as u64, 0, 0, 0],
    )?;
    Ok(())
}

fn copy(sandbox: *mut LFIBox, address: usize, bytes: &[u8]) -> LindResult<()> {
    if unsafe { lfi_box_copyto_checked(sandbox, address, bytes.as_ptr().cast(), bytes.len()) } {
        Ok(())
    } else {
        Err(LindError::Other(Errno::EFAULT))
    }
}

fn push_bytes(sandbox: *mut LFIBox, sp: &mut usize, bytes: &[u8]) -> LindResult<usize> {
    *sp = sp
        .checked_sub(bytes.len())
        .ok_or(LindError::Other(Errno::EBIG))?;
    copy(sandbox, *sp, bytes)?;
    Ok(*sp)
}

// ###################### bootstrap loader #####################


/// Returns the entry address and initial stack pointer.
pub(super) fn load(
    cage: CageId,
    sandbox: *mut LFIBox,
    info: LFIBoxInfo,
    data: &[u8],
    elf: &Elf<'_>,
    argv: &[CString],
    envp: &[CString],
) -> LindResult<(usize, usize)> {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let bad = || LindError::Other(Errno::ENOEXEC);
    if elf.program_headers.len() > 64 {
        return Err(bad());
    }
    let mut max_align = page;
    for segment in elf
        .program_headers
        .iter()
        .filter(|segment| segment.p_type == PT_LOAD && segment.p_memsz != 0)
    {
        let align = usize::try_from(segment.p_align).map_err(|_| bad())?;
        if align < page || !align.is_power_of_two() || align > 1 << 30 {
            return Err(bad());
        }
        max_align = max_align.max(align);
    }
    let base = info
        .min
        .checked_next_multiple_of(max_align)
        .ok_or_else(bad)?;
    let entry = base
        .checked_add(usize::try_from(elf.entry).map_err(|_| bad())?)
        .ok_or_else(bad)?;
    let mut entry_executable = false;
    let mut phdr = None;
    let mut mapped_ranges = Vec::new();
    let table_start = usize::try_from(elf.header.e_phoff).map_err(|_| bad())?;
    let table_size = usize::from(elf.header.e_phnum)
        .checked_mul(usize::from(elf.header.e_phentsize))
        .ok_or_else(bad)?;
    let table_end = table_start.checked_add(table_size).ok_or_else(bad)?;
    if table_end > data.len() {
        return Err(bad());
    }

    for segment in &elf.program_headers {
        if segment.p_type != PT_LOAD || segment.p_memsz == 0 {
            continue;
        }
        let start = usize::try_from(segment.p_vaddr).map_err(|_| bad())?;
        let memsz = usize::try_from(segment.p_memsz).map_err(|_| bad())?;
        let file_offset = usize::try_from(segment.p_offset).map_err(|_| bad())?;
        let filesz = usize::try_from(segment.p_filesz).map_err(|_| bad())?;
        let align = usize::try_from(segment.p_align).map_err(|_| bad())?;
        if memsz < filesz
            || start % align != file_offset % align
            || segment.p_flags & (PF_W | PF_X) == (PF_W | PF_X)
        {
            return Err(bad());
        }
        let end = start.checked_add(memsz).ok_or_else(bad)?;
        let file_end = file_offset.checked_add(filesz).ok_or_else(bad)?;
        if file_end > data.len() || end >= 1 << 30 {
            return Err(bad());
        }
        let mapped_start = start & !(page - 1);
        let mapped_end = end.checked_next_multiple_of(page).ok_or_else(bad)?;
        if mapped_ranges
            .iter()
            .any(|&(first, last)| mapped_start < last && first < mapped_end)
        {
            return Err(bad());
        }
        mapped_ranges.push((mapped_start, mapped_end));
        let address = base.checked_add(mapped_start).ok_or_else(bad)?;
        let length = mapped_end - mapped_start;
        if address
            .checked_add(length)
            .filter(|end| *end <= info.max)
            .is_none()
        {
            return Err(bad());
        }
        map(cage, address, length, true)?;
        if segment.p_flags & PF_X != 0 {
            let fill = vec![0xcc; length];
            copy(sandbox, address, &fill)?;
        }
        copy(sandbox, base + start, &data[file_offset..file_end])?;
        if segment.p_flags & PF_X != 0
            && elf.entry >= segment.p_vaddr
            && elf.entry < segment.p_vaddr + segment.p_memsz
        {
            entry_executable = true;
        }
        if phdr.is_none()
            && segment.p_flags & PF_R != 0
            && table_start >= file_offset
            && table_end <= file_end
        {
            phdr = Some(base + start + table_start - file_offset);
        }
        let prot = (if segment.p_flags & PF_R != 0 {
            libc::PROT_READ
        } else {
            0
        }) | (if segment.p_flags & PF_W != 0 {
            libc::PROT_WRITE
        } else {
            0
        }) | (if segment.p_flags & PF_X != 0 {
            libc::PROT_EXEC
        } else {
            0
        });
        protect(cage, address, length, prot).map_err(|error| {
            eprintln!("[lind-lfi] ELF segment protection/verification failed: {error:?}");
            bad()
        })?;
    }
    if !entry_executable || phdr.is_none() {
        return Err(bad());
    }

    let stack = map(cage, 0, STACK_SIZE, false)?;
    let mut sp = stack.checked_add(STACK_SIZE).ok_or_else(bad)?;
    let mut env_ptrs = Vec::with_capacity(envp.len());
    for s in envp.iter().rev() {
        env_ptrs.push(push_bytes(sandbox, &mut sp, s.as_bytes_with_nul())?);
    }
    env_ptrs.reverse();
    let mut arg_ptrs = Vec::with_capacity(argv.len());
    for s in argv.iter().rev() {
        arg_ptrs.push(push_bytes(sandbox, &mut sp, s.as_bytes_with_nul())?);
    }
    arg_ptrs.reverse();
    let mut random = [0u8; 16];
    let got = unsafe { libc::getrandom(random.as_mut_ptr().cast(), random.len(), 0) };
    if got != random.len() as isize {
        eprintln!(
            "[lind-lfi] cannot generate AT_RANDOM: {}",
            std::io::Error::last_os_error()
        );
        return Err(LindError::Other(Errno::EIO));
    }
    let random_addr = push_bytes(sandbox, &mut sp, &random)?;
    let auxv = [
        (libc::AT_PHDR, phdr.ok_or_else(bad)?),
        (libc::AT_PHENT, usize::from(elf.header.e_phentsize)),
        (libc::AT_PHNUM, usize::from(elf.header.e_phnum)),
        (libc::AT_PAGESZ, page),
        (libc::AT_BASE, 0),
        (libc::AT_ENTRY, entry),
        (libc::AT_UID, unsafe { libc::getuid() } as usize),
        (libc::AT_EUID, unsafe { libc::geteuid() } as usize),
        (libc::AT_GID, unsafe { libc::getgid() } as usize),
        (libc::AT_EGID, unsafe { libc::getegid() } as usize),
        (libc::AT_SECURE, 0),
        (libc::AT_HWCAP, unsafe { libc::getauxval(libc::AT_HWCAP) }
            as usize),
        (libc::AT_HWCAP2, unsafe { libc::getauxval(libc::AT_HWCAP2) }
            as usize),
        (libc::AT_RANDOM, random_addr),
        (libc::AT_EXECFN, arg_ptrs.first().copied().unwrap_or(0)),
        (libc::AT_NULL, 0),
    ];
    let mut words = Vec::new();
    words.push(argv.len());
    words.extend(arg_ptrs);
    words.push(0);
    words.extend(env_ptrs);
    words.push(0);
    for (tag, value) in auxv {
        words.push(tag as usize);
        words.push(value);
    }
    let bytes = words
        .len()
        .checked_mul(size_of::<usize>())
        .ok_or_else(bad)?;
    sp = sp.checked_sub(bytes).ok_or(LindError::Other(Errno::EBIG))? & !15;
    if sp < stack {
        return Err(LindError::Other(Errno::EBIG));
    }
    let data = unsafe { std::slice::from_raw_parts(words.as_ptr().cast::<u8>(), bytes) };
    copy(sandbox, sp, data)?;
    Ok((entry, sp))
}
