//! The output tap: see what the program writes to stdout and stderr.
//!
//! With the `tap` feature this module defines the C functions `write` and `writev`
//! for the whole program. The Rust standard library prints through them, so they see
//! each `println!`, panic message, and logger line. The real write comes first and is
//! unchanged, so the program keeps its terminal, its order, and its errors, and no
//! output is lost when it dies. Then a copy of the bytes goes into a fixed ring for
//! Samantha's observer thread.
//!
//! The hook runs inside any code that writes, also in signal handlers and while an
//! allocator lock is held. So it does not allocate, it does not wait for a lock (a
//! bounded try, then it drops the copy), and it keeps errno.

use libc::{c_int, c_void};

#[cfg(target_os = "linux")]
unsafe fn real_write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
    // Not dlsym(RTLD_NEXT): it finds nothing in a static musl program.
    libc::syscall(libc::SYS_write, fd, buffer, count) as isize
}

#[cfg(all(not(target_os = "linux"), feature = "tap"))]
unsafe fn next_symbol(name: &std::ffi::CStr, slot: &std::sync::atomic::AtomicUsize) -> usize {
    use std::sync::atomic::Ordering;
    let mut address = slot.load(Ordering::Acquire);
    if address == 0 {
        address = libc::dlsym(libc::RTLD_NEXT, name.as_ptr()) as usize;
        slot.store(address, Ordering::Release);
    }
    address
}

#[cfg(all(not(target_os = "linux"), feature = "tap"))]
unsafe fn real_write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
    static REAL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let address = next_symbol(c"write", &REAL);
    if address == 0 {
        return -1;
    }
    let real: unsafe extern "C" fn(c_int, *const c_void, usize) -> isize =
        std::mem::transmute(address);
    real(fd, buffer, count)
}

#[cfg(all(not(target_os = "linux"), not(feature = "tap")))]
unsafe fn real_write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
    libc::write(fd, buffer, count)
}

/// Write to stderr without observing it.
pub(crate) fn write_unobserved(mut bytes: &[u8]) {
    let mut failures = 0;
    while !bytes.is_empty() && failures < 100 {
        // SAFETY: the pointer and the length come from one live slice.
        let written = unsafe { real_write(2, bytes.as_ptr().cast(), bytes.len()) };
        if written > 0 {
            bytes = &bytes[written as usize..];
        } else {
            failures += 1; // interrupted, or a full non-blocking terminal
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[cfg(not(feature = "tap"))]
pub(crate) use inactive::*;

#[cfg(not(feature = "tap"))]
mod inactive {
    pub(crate) fn arm() -> Result<(), String> {
        Err("the crate feature 'tap' is off".into())
    }
    pub(crate) fn disarm() {}
    pub(crate) fn take(_: &mut Vec<u8>) -> Option<i32> {
        None
    }
    pub(crate) fn wait() {
        std::thread::sleep(std::time::Duration::from_secs(3_600));
    }
    pub(crate) fn wake() {}
    pub(crate) fn dropped() -> usize {
        0
    }
}

#[cfg(feature = "tap")]
pub(crate) use active::*;

#[cfg(feature = "tap")]
mod active {
    use std::cell::UnsafeCell;
    use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};

    use libc::{c_int, c_void};

    use super::real_write;

    /// A power of two. Pages that are never used cost no memory.
    const CAPACITY: usize = 1 << 20;
    /// Length (4 bytes) and file descriptor (4 bytes) before each record.
    const HEADER: usize = 8;
    /// Longer writes are copied in pieces of this size.
    const PIECE: usize = CAPACITY / 4;

    /// Writers take turns with `writing`; the one reader needs no lock.
    struct Ring {
        bytes: UnsafeCell<[u8; CAPACITY]>,
        head: AtomicUsize,
        tail: AtomicUsize,
        writing: AtomicBool,
        dropped: AtomicUsize,
    }

    // SAFETY: a writer touches only the free part, and only while it holds `writing`;
    // the reader touches only the part between tail and head.
    unsafe impl Sync for Ring {}

    static RING: Ring = Ring {
        bytes: UnsafeCell::new([0; CAPACITY]),
        head: AtomicUsize::new(0),
        tail: AtomicUsize::new(0),
        writing: AtomicBool::new(false),
        dropped: AtomicUsize::new(0),
    };
    static ARMED: AtomicBool = AtomicBool::new(false);
    static SLEEPING: AtomicBool = AtomicBool::new(false);
    static WAKE_READ: AtomicI32 = AtomicI32::new(-1);
    static WAKE_WRITE: AtomicI32 = AtomicI32::new(-1);
    static PROBE: AtomicI32 = AtomicI32::new(-1);
    static PROBED: AtomicBool = AtomicBool::new(false);

    impl Ring {
        /// Copy into the ring at a running position (it wraps around).
        unsafe fn put(&self, at: usize, source: *const u8, count: usize) {
            let base = self.bytes.get().cast::<u8>();
            let start = at % CAPACITY;
            let first = count.min(CAPACITY - start);
            std::ptr::copy_nonoverlapping(source, base.add(start), first);
            std::ptr::copy_nonoverlapping(source.add(first), base, count - first);
        }

        unsafe fn get(&self, at: usize, target: *mut u8, count: usize) {
            let base = self.bytes.get().cast::<u8>();
            let start = at % CAPACITY;
            let first = count.min(CAPACITY - start);
            std::ptr::copy_nonoverlapping(base.add(start), target, first);
            std::ptr::copy_nonoverlapping(base, target.add(first), count - first);
        }

        /// A bounded try. The holder can be this same thread (a signal handler that
        /// writes in the middle of a write), so waiting for it could never end.
        fn begin(&self) -> bool {
            for attempt in 0..400 {
                if self
                    .writing
                    .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
                    .is_ok()
                {
                    return true;
                }
                if attempt < 100 {
                    std::hint::spin_loop();
                } else {
                    // SAFETY: sched_yield has no preconditions.
                    unsafe { libc::sched_yield() };
                }
            }
            false
        }

        unsafe fn push(&self, fd: c_int, source: *const u8, count: usize) {
            if !self.begin() {
                self.dropped.fetch_add(count, Ordering::Relaxed);
                return;
            }
            let mut done = 0;
            while done < count {
                let piece = (count - done).min(PIECE);
                let head = self.head.load(Ordering::Relaxed);
                let used = head.wrapping_sub(self.tail.load(Ordering::Acquire));
                if used + HEADER + piece > CAPACITY {
                    self.dropped.fetch_add(count - done, Ordering::Relaxed);
                    break;
                }
                let mut header = [0u8; HEADER];
                header[..4].copy_from_slice(&(piece as u32).to_ne_bytes());
                header[4..].copy_from_slice(&fd.to_ne_bytes());
                self.put(head, header.as_ptr(), HEADER);
                self.put(head.wrapping_add(HEADER), source.add(done), piece);
                // SeqCst pairs with the reader, which says it sleeps and then looks.
                self.head
                    .store(head.wrapping_add(HEADER + piece), Ordering::SeqCst);
                done += piece;
            }
            self.writing.store(false, Ordering::Release);
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn errno() -> *mut c_int {
        libc::__errno_location()
    }

    #[cfg(not(target_os = "linux"))]
    unsafe fn errno() -> *mut c_int {
        libc::__error()
    }

    /// After a real write: is this one to observe?
    fn watched(fd: c_int) -> bool {
        if fd == 1 || fd == 2 {
            return ARMED.load(Ordering::Relaxed);
        }
        if fd >= 0 && fd == PROBE.load(Ordering::Relaxed) {
            PROBED.store(true, Ordering::Relaxed);
        }
        false
    }

    /// # Safety
    /// The contract of write(2).
    #[no_mangle]
    pub unsafe extern "C" fn write(fd: c_int, buffer: *const c_void, count: usize) -> isize {
        let written = real_write(fd, buffer, count);
        if written > 0 && watched(fd) {
            let saved = *errno();
            RING.push(fd, buffer.cast(), written as usize);
            wake();
            *errno() = saved;
        }
        written
    }

    #[cfg(target_os = "linux")]
    unsafe fn real_writev(fd: c_int, parts: *const libc::iovec, count: c_int) -> isize {
        libc::syscall(libc::SYS_writev, fd, parts, count) as isize
    }

    #[cfg(not(target_os = "linux"))]
    unsafe fn real_writev(fd: c_int, parts: *const libc::iovec, count: c_int) -> isize {
        static REAL: AtomicUsize = AtomicUsize::new(0);
        let address = super::next_symbol(c"writev", &REAL);
        if address == 0 {
            return -1;
        }
        let real: unsafe extern "C" fn(c_int, *const libc::iovec, c_int) -> isize =
            std::mem::transmute(address);
        real(fd, parts, count)
    }

    /// # Safety
    /// The contract of writev(2).
    #[no_mangle]
    pub unsafe extern "C" fn writev(fd: c_int, parts: *const libc::iovec, count: c_int) -> isize {
        let written = real_writev(fd, parts, count);
        if written > 0 && watched(fd) {
            let saved = *errno();
            let mut left = written as usize;
            for index in 0..count as usize {
                let part = &*parts.add(index);
                let taken = part.iov_len.min(left);
                if taken > 0 {
                    RING.push(fd, part.iov_base.cast(), taken);
                }
                left -= taken;
            }
            wake();
            *errno() = saved;
        }
        written
    }

    /// Wake the reader if it sleeps. Safe in a signal handler.
    pub(crate) fn wake() {
        if SLEEPING.swap(false, Ordering::SeqCst) {
            let byte = [1u8];
            // SAFETY: a one-byte write from a live buffer; the pipe does not block.
            unsafe { real_write(WAKE_WRITE.load(Ordering::Relaxed), byte.as_ptr().cast(), 1) };
        }
    }

    /// The next record: its bytes replace `buffer`. One reader at a time.
    pub(crate) fn take(buffer: &mut Vec<u8>) -> Option<i32> {
        let tail = RING.tail.load(Ordering::Relaxed);
        if tail == RING.head.load(Ordering::SeqCst) {
            return None;
        }
        let mut header = [0u8; HEADER];
        // SAFETY: the bytes between tail and head hold whole records.
        unsafe { RING.get(tail, header.as_mut_ptr(), HEADER) };
        let [a, b, c, d, e, f, g, h] = header;
        let count = u32::from_ne_bytes([a, b, c, d]) as usize;
        buffer.clear();
        buffer.resize(count, 0);
        // SAFETY: as above; the buffer has room for `count` bytes.
        unsafe { RING.get(tail.wrapping_add(HEADER), buffer.as_mut_ptr(), count) };
        RING.tail
            .store(tail.wrapping_add(HEADER + count), Ordering::Release);
        Some(i32::from_ne_bytes([e, f, g, h]))
    }

    /// Sleep until there is something to take.
    pub(crate) fn wait() {
        SLEEPING.store(true, Ordering::SeqCst);
        if RING.tail.load(Ordering::Relaxed) != RING.head.load(Ordering::SeqCst) {
            SLEEPING.store(false, Ordering::SeqCst);
            return;
        }
        let mut poll = libc::pollfd {
            fd: WAKE_READ.load(Ordering::Relaxed),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut bytes = [0u8; 64];
        // SAFETY: one live pollfd, and a read into a live buffer. The timeout is only
        // a safety net.
        unsafe {
            if libc::poll(&mut poll, 1, 5_000) > 0 {
                libc::read(poll.fd, bytes.as_mut_ptr().cast(), bytes.len());
            }
        }
    }

    /// Bytes of output that Samantha did not see since the last call.
    pub(crate) fn dropped() -> usize {
        RING.dropped.swap(0, Ordering::Relaxed)
    }

    fn pipe() -> std::io::Result<(c_int, c_int)> {
        let mut ends = [0 as c_int; 2];
        // SAFETY: pipe fills the two descriptors; fcntl gets valid ones.
        unsafe {
            if libc::pipe(ends.as_mut_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            for end in ends {
                libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC);
                libc::fcntl(end, libc::F_SETFL, libc::O_NONBLOCK);
            }
        }
        Ok((ends[0], ends[1]))
    }

    /// Start to observe. Fails when the standard library does not write through this
    /// module, so that Samantha never says that she watches output that she cannot see.
    pub(crate) fn arm() -> Result<(), String> {
        let (read, write) = pipe().map_err(|error| error.to_string())?;
        PROBE.store(write, Ordering::SeqCst);
        {
            use std::io::Write;
            use std::os::fd::FromRawFd;
            // SAFETY: this function owns `write`. A File writes with the same function
            // as stdout.
            let mut file = unsafe { std::fs::File::from_raw_fd(write) };
            let _ = file.write(b"x");
        }
        PROBE.store(-1, Ordering::SeqCst);
        // SAFETY: this function owns `read`.
        unsafe { libc::close(read) };
        if !PROBED.load(Ordering::SeqCst) {
            return Err("this build does not route output through Samantha".into());
        }
        let (read, write) = pipe().map_err(|error| error.to_string())?;
        WAKE_READ.store(read, Ordering::SeqCst);
        WAKE_WRITE.store(write, Ordering::SeqCst);
        ARMED.store(true, Ordering::SeqCst);
        Ok(())
    }

    pub(crate) fn disarm() {
        ARMED.store(false, Ordering::SeqCst);
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// One test, because the ring is one per process.
        #[test]
        fn ring_keeps_order_wraps_and_drops_when_full() {
            arm().expect("the standard library writes through the hook");
            disarm();
            let push = |fd, text: &[u8]| unsafe { RING.push(fd, text.as_ptr(), text.len()) };
            let mut buffer = Vec::new();
            for round in 0..60_000u32 {
                let text = format!("line {round} {}", "x".repeat(round as usize % 97));
                push(1 + (round % 2) as i32, text.as_bytes());
                assert_eq!(take(&mut buffer), Some(1 + (round % 2) as i32));
                assert_eq!(buffer, text.as_bytes());
            }
            assert!(
                RING.head.load(Ordering::Relaxed) > 2 * CAPACITY,
                "it wrapped"
            );
            assert_eq!(take(&mut buffer), None);

            let long = vec![b'y'; PIECE + 10];
            push(1, &long);
            assert_eq!((take(&mut buffer), buffer.len()), (Some(1), PIECE));
            assert_eq!((take(&mut buffer), buffer.len()), (Some(1), 10));

            for _ in 0..5 {
                push(1, &vec![b'z'; PIECE - HEADER]);
            }
            assert_eq!(dropped(), PIECE - HEADER);
            while take(&mut buffer).is_some() {}

            // A signal handler that writes while this thread is in the middle of a
            // write must return, and lose only its own copy.
            assert!(RING.begin());
            push(2, b"from a handler");
            RING.writing.store(false, Ordering::Release);
            assert_eq!((dropped(), take(&mut buffer)), (14, None));

            let writers: Vec<_> = (0..4)
                .map(|writer| {
                    std::thread::spawn(move || {
                        for index in 0..500 {
                            let text = format!("{writer}:{index}");
                            unsafe { RING.push(1, text.as_ptr(), text.len()) };
                            wake();
                        }
                    })
                })
                .collect();
            let mut next = [0; 4];
            let mut seen = 0;
            loop {
                let finished = writers.iter().all(|writer| writer.is_finished());
                while take(&mut buffer).is_some() {
                    let text = String::from_utf8(buffer.clone()).unwrap();
                    let (writer, index) = text.split_once(':').unwrap();
                    let (writer, index): (usize, usize) =
                        (writer.parse().unwrap(), index.parse().unwrap());
                    assert!(index >= next[writer], "order per writer");
                    next[writer] = index + 1;
                    seen += 1;
                }
                if finished {
                    break;
                }
                std::thread::yield_now();
            }
            assert!(
                seen + dropped() / 3 >= 2_000,
                "every record is seen or counted"
            );
        }
    }
}
