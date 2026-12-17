use lind_if::{
    Errno, HostAddress, LindDuplicateMappingArgs, LindError, LindMmapArgs, LindMprotectArgs,
    LindMunmapArgs, LindResult,
};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::OnceLock;

// Temporary workaround for eager fork copies, not a snapshot or a required
// interface. Linux proc-memory reads can copy PROT_NONE pages without changing
// the source protections. Open before chroot, where /proc may be unavailable.
// A copy-on-write fork implementation would replace eager copying and eliminate
// the need for this descriptor wherever it handles those mappings.
pub(crate) fn snapshot_mem_fd() -> std::io::Result<RawFd> {
    static FD: OnceLock<Result<OwnedFd, i32>> = OnceLock::new();
    match FD.get_or_init(|| {
        let fd = unsafe { libc::open(c"/proc/self/mem".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }) {
        Ok(fd) => Ok(fd.as_raw_fd()),
        Err(errno) => Err(std::io::Error::from_raw_os_error(*errno)),
    }
}

pub(crate) fn validate_reservation(args: &LindMmapArgs, length: u64) -> LindResult<()> {
    if args.address != 0
        || args.length != length
        || args.prot != libc::PROT_NONE
        || args.flags != (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS)
        || args.fd != -1
        || args.offset != 0
    {
        return Err(LindError::Other(Errno::EINVAL));
    }
    Ok(())
}

pub(crate) fn last_error() -> LindError {
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .expect("host memory operation failed without an errno");
    LindError::Other(
        Errno::from_discriminant(errno)
            .unwrap_or_else(|_| panic!("unknown host memory-operation errno: {errno}")),
    )
}

pub(crate) fn mmap_result(address: *mut libc::c_void) -> LindResult<HostAddress> {
    if address == libc::MAP_FAILED {
        Err(last_error())
    } else {
        Ok(address as HostAddress)
    }
}

pub(crate) fn mprotect(args: &LindMprotectArgs) -> LindResult<()> {
    let result = unsafe {
        libc::mprotect(
            args.address as *mut libc::c_void,
            args.length as usize,
            args.prot,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

pub(crate) fn munmap(args: &LindMunmapArgs) -> LindResult<()> {
    let result = unsafe { libc::munmap(args.address as *mut libc::c_void, args.length as usize) };
    if result == 0 {
        Ok(())
    } else {
        Err(last_error())
    }
}

/// Duplicate a mapping into an already reserved destination. The closures
/// install destination mappings and protections, including runtime pkeys.
pub(crate) fn duplicate_host_mapping(
    args: &LindDuplicateMappingArgs,
    mut map: impl FnMut(&LindMmapArgs) -> LindResult<HostAddress>,
    mut protect: impl FnMut(HostAddress, u64, i32) -> LindResult<()>,
) -> LindResult<()> {
    let source =
        usize::try_from(args.source_address).map_err(|_| LindError::Other(Errno::EINVAL))?;
    let destination =
        usize::try_from(args.destination_address).map_err(|_| LindError::Other(Errno::EINVAL))?;
    let length = usize::try_from(args.length).map_err(|_| LindError::Other(Errno::EINVAL))?;
    if length == 0
        || source.checked_add(length).is_none()
        || destination.checked_add(length).is_none()
    {
        return Err(LindError::Other(Errno::EINVAL));
    }

    if args.flags & libc::MAP_SHARED != 0 {
        let temporary = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                length,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if temporary == libc::MAP_FAILED {
            return Err(last_error());
        }
        let result = unsafe {
            libc::mremap(
                source as *mut libc::c_void,
                0,
                length,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                temporary,
            )
        };
        if result == libc::MAP_FAILED {
            let error = last_error();
            unsafe { libc::munmap(temporary, length) };
            return Err(error);
        }
        if let Err(error) = protect(temporary as u64, args.length, args.prot) {
            unsafe { libc::munmap(temporary, length) };
            return Err(error);
        }
        let result = unsafe {
            libc::mremap(
                temporary,
                length,
                length,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                destination as *mut libc::c_void,
            )
        };
        if result == libc::MAP_FAILED {
            let error = last_error();
            unsafe { libc::munmap(temporary, length) };
            return Err(error);
        }
        return Ok(());
    }

    let mapped = map(&LindMmapArgs {
        address: args.destination_address,
        length: args.length,
        prot: libc::PROT_READ | libc::PROT_WRITE,
        flags: libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
        fd: -1,
        offset: 0,
    })?;
    if mapped != args.destination_address {
        eprintln!(
            "duplicate mapping returned {mapped:#x}, expected {:#x}",
            args.destination_address
        );
        return Err(LindError::Other(Errno::EIO));
    }
    let fd = snapshot_mem_fd().map_err(|error| {
        eprintln!("cannot open process memory for fork: {error}");
        LindError::Other(error.raw_os_error()
            .and_then(|code| Errno::from_discriminant(code).ok())
            .unwrap_or(Errno::EIO))
    })?;
    let mut copied = 0usize;
    while copied < length {
        let count = (length - copied).min(1 << 20);
        let offset = i64::try_from(source + copied).map_err(|_| LindError::Other(Errno::EINVAL))?;
        let result = unsafe {
            libc::pread(
                fd,
                (destination + copied) as *mut libc::c_void,
                count,
                offset,
            )
        };
        if result < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            eprintln!("duplicate mapping read failed: {error}");
            return Err(LindError::Other(
                error
                    .raw_os_error()
                    .and_then(|code| Errno::from_discriminant(code).ok())
                    .unwrap_or(Errno::EIO),
            ));
        }
        if result == 0 {
            eprintln!(
                "duplicate mapping returned a short read at {:#x}",
                source + copied
            );
            return Err(LindError::Other(Errno::EIO));
        }
        copied += result as usize;
    }
    protect(args.destination_address, args.length, args.prot)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: usize = 4096;

    struct Mapping(*mut libc::c_void);

    impl Mapping {
        fn new(prot: i32, flags: i32, fd: i32) -> Self {
            let address = unsafe { libc::mmap(std::ptr::null_mut(), PAGE, prot, flags, fd, 0) };
            assert_ne!(address, libc::MAP_FAILED);
            Self(address)
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            assert_eq!(unsafe { libc::munmap(self.0, PAGE) }, 0);
        }
    }

    fn duplicate(source: &Mapping, destination: &Mapping, prot: i32, flags: i32) -> LindResult<()> {
        duplicate_host_mapping(
            &LindDuplicateMappingArgs {
                source_cage_id: 1,
                source_address: source.0 as u64,
                destination_cage_id: 2,
                destination_address: destination.0 as u64,
                length: PAGE as u64,
                prot,
                flags,
            },
            |args| {
                mmap_result(unsafe {
                    libc::mmap(
                        args.address as *mut _,
                        args.length as usize,
                        args.prot,
                        args.flags,
                        args.fd,
                        args.offset as libc::off_t,
                    )
                })
            },
            |address, length, prot| {
                mprotect(&LindMprotectArgs {
                    address,
                    length,
                    prot,
                })
            },
        )
    }

    #[test]
    fn duplicate_preserves_private_prot_none_and_shared_closed_file() {
        let private = Mapping::new(
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
        );
        let child_private =
            Mapping::new(libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        unsafe {
            *(private.0 as *mut u8) = 42;
            assert_eq!(libc::mprotect(private.0, PAGE, libc::PROT_NONE), 0);
        }
        duplicate(&private, &child_private, libc::PROT_NONE, libc::MAP_PRIVATE).unwrap();
        unsafe {
            assert_eq!(
                libc::mprotect(child_private.0, PAGE, libc::PROT_READ | libc::PROT_WRITE),
                0
            );
            assert_eq!(*(child_private.0 as *const u8), 42);
            *(child_private.0 as *mut u8) = 43;
            assert_eq!(libc::mprotect(private.0, PAGE, libc::PROT_READ), 0);
            assert_eq!(*(private.0 as *const u8), 42);
        }

        let file = unsafe { libc::memfd_create(c"fork-shared".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(file >= 0);
        let file = unsafe { OwnedFd::from_raw_fd(file) };
        assert_eq!(
            unsafe { libc::ftruncate(file.as_raw_fd(), PAGE as libc::off_t) },
            0
        );
        let shared = Mapping::new(
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
        );
        let child_shared =
            Mapping::new(libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        unsafe {
            *(shared.0 as *mut u8) = 7;
            assert_eq!(libc::mprotect(shared.0, PAGE, libc::PROT_NONE), 0);
        }
        drop(file);
        duplicate(&shared, &child_shared, libc::PROT_NONE, libc::MAP_SHARED).unwrap();
        unsafe {
            assert_eq!(
                libc::mprotect(child_shared.0, PAGE, libc::PROT_READ | libc::PROT_WRITE),
                0
            );
            *(child_shared.0 as *mut u8) = 8;
            assert_eq!(libc::mprotect(shared.0, PAGE, libc::PROT_READ), 0);
            assert_eq!(*(shared.0 as *const u8), 8);
        }
    }

    #[test]
    fn duplicate_reports_inaccessible_file_pages() {
        let file = unsafe { libc::memfd_create(c"fork-short-file".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(file >= 0);
        let file = unsafe { OwnedFd::from_raw_fd(file) };
        let source = Mapping::new(libc::PROT_NONE, libc::MAP_PRIVATE, file.as_raw_fd());
        let destination =
            Mapping::new(libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1);
        assert!(duplicate(&source, &destination, libc::PROT_NONE, libc::MAP_PRIVATE).is_err());
    }
}
