//! The website's port over a restart.  systemd holds the listening socket (its
//! file descriptor store) while one process ends and the next one opens the
//! store, so whoever comes in between waits and sees no error page.
//!
//! Needs `NotifyAccess=main` and `FileDescriptorStoreMax=1` in the unit.
//! Without them, or away from Linux, the port is opened as always.

use std::net::TcpListener;

/// The port `addr`, and whether the process before this one left it open.
pub fn listen(addr: &str) -> std::io::Result<(TcpListener, bool)> {
    #[cfg(target_os = "linux")]
    {
        if let Some(l) = linux::left_open(addr) {
            return Ok((l, true));
        }
        let l = TcpListener::bind(addr)?;
        if let Some(to) = std::env::var_os("NOTIFY_SOCKET")
            && let Err(e) = linux::leave(&l, &to)
        {
            eprintln!("av2-server: the port is not kept over a restart ({e})");
        }
        Ok((l, false))
    }
    #[cfg(not(target_os = "linux"))]
    TcpListener::bind(addr).map(|l| (l, false))
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::OsStr;
    use std::io::{Error, ErrorKind, Result};
    use std::mem::{size_of, zeroed};
    use std::net::{TcpListener, ToSocketAddrs};
    use std::os::fd::{AsRawFd, FromRawFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::UnixDatagram;

    const NAME: &str = "web";
    /// Connections that can wait for the next process.
    const WAITING: libc::c_int = 4096;

    /// The socket systemd held for this process, if it is one of `addr`.
    pub fn left_open(addr: &str) -> Option<TcpListener> {
        let var = |k: &str| std::env::var(k).ok();
        if var("LISTEN_PID")?.parse::<u32>().ok()? != std::process::id() {
            return None;
        }
        let n = var("LISTEN_FDS")?.parse::<usize>().ok()?;
        let i = var("LISTEN_FDNAMES")?.split(':').position(|x| x == NAME)?;
        if i >= n { None } else { taken(3 + i as RawFd, addr) }
    }

    /// The listener behind `fd`, which this process was given.
    pub fn taken(fd: RawFd, addr: &str) -> Option<TcpListener> {
        // SAFETY: the caller was given `fd` and uses it nowhere else.
        let l = unsafe { TcpListener::from_raw_fd(fd) };
        // It came without this flag: the programs we start must not get it.
        // SAFETY: a call on an open descriptor.
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        let at = l.local_addr().ok()?;
        addr.to_socket_addrs().ok()?.any(|a| a == at).then_some(l)
    }

    /// Hands systemd (`to`, its `NOTIFY_SOCKET`) a copy of the listening socket.
    pub fn leave(l: &TcpListener, to: &OsStr) -> Result<()> {
        // SAFETY: a call on an open socket; it only makes its queue longer.
        if unsafe { libc::listen(l.as_raw_fd(), WAITING) } != 0 {
            return Err(Error::last_os_error());
        }
        let path = to.as_bytes();
        // SAFETY: all zeros is a valid value of this plain C struct.
        let mut at: libc::sockaddr_un = unsafe { zeroed() };
        if path.is_empty() || path.len() >= at.sun_path.len() {
            return Err(Error::new(ErrorKind::InvalidInput, "NOTIFY_SOCKET"));
        }
        at.sun_family = libc::AF_UNIX as libc::sa_family_t;
        for (d, s) in at.sun_path.iter_mut().zip(path) {
            *d = *s as libc::c_char;
        }
        // An abstract address: it starts with `@` in the variable and with 0 here.
        if path[0] == b'@' {
            at.sun_path[0] = 0;
        }
        let said = format!("FDSTORE=1\nFDNAME={NAME}");
        let fd = l.as_raw_fd();
        let mut iov = libc::iovec { iov_base: said.as_ptr() as *mut libc::c_void, iov_len: said.len() };
        // `u64`s, so that the header in it is aligned.
        let mut room = [0u64; 8];
        let s = UnixDatagram::unbound()?;
        // SAFETY: every pointer in `m` is to a local that outlives the call, and
        // `room` holds one header and one descriptor (24 of its 64 bytes).
        let sent = unsafe {
            let mut m: libc::msghdr = zeroed();
            m.msg_name = (&raw mut at).cast();
            m.msg_namelen = (std::mem::offset_of!(libc::sockaddr_un, sun_path) + path.len()) as _;
            m.msg_iov = &raw mut iov;
            m.msg_iovlen = 1;
            m.msg_control = room.as_mut_ptr().cast();
            m.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&raw const m);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            libc::CMSG_DATA(c).cast::<RawFd>().write_unaligned(fd);
            libc::sendmsg(s.as_raw_fd(), &raw const m, libc::MSG_NOSIGNAL)
        };
        if sent < 0 { Err(Error::last_os_error()) } else { Ok(()) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::{Read, Write};
        use std::net::TcpStream;

        /// What systemd does with the message: the text and the descriptor.
        fn received(s: &UnixDatagram) -> (String, RawFd) {
            let mut text = [0u8; 256];
            let mut iov = libc::iovec { iov_base: text.as_mut_ptr().cast(), iov_len: text.len() };
            let mut room = [0u64; 8];
            // SAFETY: as in `leave`.
            unsafe {
                let mut m: libc::msghdr = zeroed();
                m.msg_iov = &raw mut iov;
                m.msg_iovlen = 1;
                m.msg_control = room.as_mut_ptr().cast();
                m.msg_controllen = size_of::<[u64; 8]>() as _;
                let n = libc::recvmsg(s.as_raw_fd(), &raw mut m, 0);
                assert!(n > 0, "{}", Error::last_os_error());
                let c = libc::CMSG_FIRSTHDR(&raw const m);
                assert!(!c.is_null() && (*c).cmsg_type == libc::SCM_RIGHTS);
                let fd = libc::CMSG_DATA(c).cast::<RawFd>().read_unaligned();
                (String::from_utf8(text[..n as usize].to_vec()).unwrap(), fd)
            }
        }

        #[test]
        fn who_comes_between_two_processes_waits_for_the_second() {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("notify");
            let systemd = UnixDatagram::bind(&path).unwrap();
            let first = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = first.local_addr().unwrap().to_string();
            leave(&first, path.as_os_str()).unwrap();
            let (said, held) = received(&systemd);
            assert_eq!(said, "FDSTORE=1\nFDNAME=web");
            // The first process ends; nobody accepts, and nobody is refused.
            drop(first);
            let mut visitors: Vec<TcpStream> = (0..200).map(|_| TcpStream::connect(&addr).unwrap()).collect();
            for v in &mut visitors {
                v.write_all(b"hi").unwrap();
            }
            // SAFETY: a copy for the second process, as systemd makes one.
            let given = unsafe { libc::dup(held) };
            let second = taken(given, &addr).unwrap();
            for _ in 0..200 {
                let mut said = [0u8; 2];
                second.accept().unwrap().0.read_exact(&mut said).unwrap();
                assert_eq!(&said, b"hi");
            }
            // Another address in the settings: not this socket.
            // SAFETY: as above.
            assert!(taken(unsafe { libc::dup(held) }, "127.0.0.1:1").is_none());
        }
    }
}
