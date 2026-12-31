//! One-shot macOS writer. No path, command, arguments or environment from
//! the model. Only stdin (payload), stdout (pinned empty file), stderr (ACK).
use std::io;

#[link(name = "sandbox")]
unsafe extern "C" {
    fn sandbox_init(
        profile: *const libc::c_char,
        flags: u64,
        error: *mut *mut libc::c_char,
    ) -> libc::c_int;
}
fn restrict() -> io::Result<()> {
    for (resource, cap) in [
        (libc::RLIMIT_CORE, 0),
        (libc::RLIMIT_CPU, 2),
        (libc::RLIMIT_FSIZE, 4096),
    ] {
        let limit = libc::rlimit {
            rlim_cur: cap,
            rlim_max: cap,
        };
        let mut prior = limit;
        // SAFETY: initialized limit structs; never raise an inherited limit.
        if unsafe { libc::getrlimit(resource, &mut prior) } != 0
            || prior.rlim_cur < cap
            || unsafe { libc::setrlimit(resource, &limit) } != 0
            || unsafe { libc::getrlimit(resource, &mut prior) } != 0
            || prior.rlim_cur != cap
            || prior.rlim_max != cap
        {
            return Err(io::Error::other("limit unavailable"));
        }
    }
    // SAFETY: literal NUL-terminated policy, installed once in this child
    // before consuming any input. No network, fork, exec or pathname grants.
    if unsafe {
        sandbox_init(
            c"(version 1)(deny default)".as_ptr(),
            0,
            std::ptr::null_mut(),
        )
    } != 0
    {
        return Err(io::Error::other("sandbox unavailable"));
    }
    if std::fs::File::open(".").err().map(|e| e.kind()) != Some(io::ErrorKind::PermissionDenied) {
        return Err(io::Error::other("containment probe failed"));
    }
    Ok(())
}
// Darwin reports peak RSS in bytes. Placement check only; this backend
// supports a bounded fixed buffer, not arbitrary processes with RSS quotas.
fn check_memory() -> io::Result<()> {
    let mut usage = std::mem::MaybeUninit::<libc::rusage>::uninit();
    // SAFETY: getrusage initializes the output on success.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) } != 0
        || !(1..=(64 << 20)).contains(&unsafe { usage.assume_init() }.ru_maxrss)
    {
        return Err(io::Error::other("RAM reservation exceeded"));
    }
    Ok(())
}
// Allocate exactly one writable page, ending the payload at a PROT_NONE
// boundary. No allocator, buffered I/O, formatting or destructors on the
// input path, even for overflow or errors. The child owns the mapping until
// _exit. This is a payload bound, NOT an address-space limit for other code.
fn payload() -> io::Result<&'static mut [u8]> {
    const MAX: usize = 4096;
    // SAFETY: anonymous private mapping; check page size and both system
    // calls before exposing the unique writable slice. No other aliases.
    unsafe {
        let page = libc::sysconf(libc::_SC_PAGESIZE);
        if !(4096..=16384).contains(&page) {
            return Err(io::Error::other("unsupported page size"));
        }
        let page = page as usize;
        let base = libc::mmap(
            std::ptr::null_mut(),
            page * 2,
            libc::PROT_NONE,
            libc::MAP_ANON | libc::MAP_PRIVATE,
            -1,
            0,
        );
        if base == libc::MAP_FAILED
            || libc::mprotect(base, page, libc::PROT_READ | libc::PROT_WRITE) != 0
        {
            return Err(io::Error::last_os_error());
        }
        let start = base.cast::<u8>().add(page - MAX);
        start.write_volatile(0);
        Ok(std::slice::from_raw_parts_mut(start, MAX))
    }
}
pub fn run() -> io::Result<()> {
    let bytes = payload()?;
    restrict()?;
    check_memory()?;
    transfer(bytes)
}
fn transfer(bytes: &mut [u8]) -> ! {
    let mut used = 0;
    let mut excess = 0u8;
    // SAFETY: all I/O uses live buffers and exact lengths. read returns at
    // most the remaining capacity; one separate byte detects overflow. An
    // interrupted or short write is uncertain, never retried as a new tool.
    unsafe {
        if libc::write(2, b"FIX2".as_ptr().cast(), 4) != 4 {
            libc::_exit(4);
        }
        while used < bytes.len() {
            let n = libc::read(0, bytes.as_mut_ptr().add(used).cast(), bytes.len() - used);
            if n < 0 {
                libc::_exit(4);
            }
            if n == 0 {
                break;
            }
            used += n as usize;
        }
        if used == bytes.len() && libc::read(0, std::ptr::addr_of_mut!(excess).cast(), 1) != 0 {
            libc::_exit(4);
        }
        if libc::write(1, bytes.as_ptr().cast(), used) != used as isize {
            libc::_exit(4);
        }
        libc::_exit(0)
    }
}
