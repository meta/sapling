/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Passing open file descriptors alongside a request, over `SCM_RIGHTS`.
//!
//! Descriptors travel out of band. The kernel delivers them with the first
//! byte of the `sendmsg` they were attached to, and a receiver has no way to
//! tell from the bytes alone which message they belonged to, so thrift binds
//! them to one with a sequence number that both ends count independently
//! (`FdMetadata`, `RpcMetadata.thrift:247-250`). Getting either side of that
//! count wrong makes the peer reject the request rather than silently take the
//! wrong descriptors, which is the one saving grace of the design.
//!
//! Unix sockets only. Under TLS they ride the records that end their frame,
//! where a C++ server finds them: it builds an `AsyncFdSocket` for every
//! `AF_UNIX` connection, keeps it under Fizz (`Cpp2Worker.cpp:322-331`,
//! `SSLUtil.cpp:272-273`), and takes descriptors from whatever its transport
//! wraps (`FdSocket.cpp:72`). The C++ client passes them only after
//! `StopTLS`, whose TLS extension rustls cannot send.

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::mem::MaybeUninit;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::BorrowedFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::fd::RawFd;

/// An owned descriptor, where there are descriptors. Windows has no
/// `SCM_RIGHTS` and no `std::os::fd`, so the type is uninhabited there and
/// every signature mentioning it stays compilable while none of them can be
/// called.
#[cfg(unix)]
pub type Fd = OwnedFd;

#[cfg(not(unix))]
#[derive(Debug)]
pub enum Fd {}

/// `SCM_MAX_FD` from `linux/include/net/scm.h`, unchanged for effectively all
/// of Linux history. `sendmsg` fails with `EINVAL` past it, and folly
/// deliberately does not check, leaving it to "the front-end that accepts
/// FDs" (`AsyncFdSocket.cpp:199-202`), a front-end I could not find anywhere
/// in thrift, so this is it.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const MAX_FDS_PER_MESSAGE: usize = 253;

/// `folly::SocketFds::kNoSeqNum`. Also what C++ puts on the wire when it finds
/// it is not on an FD-capable socket after all, which guarantees the peer
/// rejects the message rather than pairing it with someone else's descriptors
/// (`FdSocket.cpp:117-132`).
pub(crate) const NO_SEQ_NUM: i64 = -1;

/// The counter is "descriptors sent on this socket so far", and it wraps to
/// zero rather than going negative, see `detail::addSocketFdsSeqNum` and
/// `SocketFds.h:146-147`. A negative value would collide with [`NO_SEQ_NUM`].
#[cfg(unix)]
pub(crate) fn advance_seq(seq: i64, count: usize) -> i64 {
    let count = i64::try_from(count).unwrap_or(i64::MAX);
    seq.checked_add(count).unwrap_or(0)
}

/// Write `buf` with `fds` attached to its first byte.
///
/// The caller must have arranged for `buf` to end at the end of the message
/// the descriptors belong to. That is the invariant the whole scheme rests on:
/// the peer reads ancillary data one `recvmsg` at a time and pairs each batch
/// with the message that finishes in it, so descriptors that arrive with the
/// first byte of a buffer ending mid-message would be paired with the wrong
/// one (`AsyncFdSocket.h:98-111`).
#[cfg(unix)]
pub(crate) fn send_with_fds(
    socket: RawFd,
    buf: &[u8],
    fds: &[BorrowedFd<'_>],
) -> io::Result<usize> {
    if buf.is_empty() {
        // C++ fails the write outright here, because ancillary data with no
        // bytes to ride on is silently dropped by the kernel
        // (`AsyncFdSocket.cpp:78-84`).
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "cannot send file descriptors without at least one data byte",
        ));
    }

    let raw: Vec<RawFd> = fds.iter().map(AsRawFd::as_raw_fd).collect();
    let payload = u32::try_from(std::mem::size_of_val(&raw[..])).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} file descriptors overflow a control message", fds.len()),
        )
    })?;
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(payload) } as usize];

    let mut iov = libc::iovec {
        iov_base: buf.as_ptr() as *mut libc::c_void,
        iov_len: buf.len(),
    };
    // SAFETY: `msghdr` has private padding on some targets, so it is zeroed
    // rather than built field by field. Every pointer written into it below
    // outlives the `sendmsg` call.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;

    // SAFETY: `control` is sized by `CMSG_SPACE` for exactly this payload, so
    // the header and the descriptors both fit; `CMSG_FIRSTHDR` is non-null
    // because `msg_controllen` is at least one header.
    unsafe {
        let header = libc::CMSG_FIRSTHDR(&raw const message);
        (*header).cmsg_level = libc::SOL_SOCKET;
        (*header).cmsg_type = libc::SCM_RIGHTS;
        (*header).cmsg_len = libc::CMSG_LEN(payload) as _;
        std::ptr::copy_nonoverlapping(raw.as_ptr(), libc::CMSG_DATA(header).cast(), raw.len());
        message.msg_controllen = libc::CMSG_SPACE(payload) as _;
    }

    // SAFETY: `message` is fully initialized above and borrows only live data.
    let written = unsafe { libc::sendmsg(socket, &raw const message, libc::MSG_NOSIGNAL) };
    if written < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(written as usize)
}

#[cfg(target_os = "linux")]
const RECV_FLAGS: libc::c_int = libc::MSG_CMSG_CLOEXEC;
#[cfg(all(unix, not(target_os = "linux")))]
const RECV_FLAGS: libc::c_int = 0;

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const MAX_FDS_RECEIVED: usize = MAX_FDS_PER_MESSAGE;
#[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
pub(crate) const MAX_FDS_RECEIVED: usize = 254;

// SAFETY: `CMSG_SPACE` is arithmetic on its argument and touches nothing.
#[cfg(unix)]
const CONTROL_LEN: usize =
    unsafe { libc::CMSG_SPACE((std::mem::size_of::<RawFd>() * MAX_FDS_RECEIVED) as u32) } as usize;

#[cfg(unix)]
#[repr(C, align(8))]
pub(crate) struct Control([MaybeUninit<u8>; CONTROL_LEN]);

#[cfg(unix)]
impl Control {
    pub(crate) fn new() -> Self {
        Control([MaybeUninit::uninit(); CONTROL_LEN])
    }
}

#[cfg(unix)]
impl AsMut<[MaybeUninit<u8>]> for Control {
    fn as_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        &mut self.0
    }
}

#[cfg(unix)]
pub(crate) enum Ancillary {
    Whole(Vec<OwnedFd>),
    Truncated,
}

/// Read into `buf`, collecting any descriptors that arrive with it. The first
/// element of the returned pair is how many bytes of `buf` the kernel wrote,
/// and so how many of them are now initialized.
///
/// `buf` is uninitialized because the caller's is: it comes straight off a
/// `ReadBuf`, and turning that into a `&mut [u8]` to pass here would be
/// producing a reference to memory that holds no `u8` yet. Nothing below reads
/// the buffer -- only its address and length reach `recvmsg` -- so taking it
/// uninitialized costs nothing and keeps the reference honest.
///
/// An empty batch is not a batch: the kernel delivers ancillary data only on
/// the read that carries the first byte it was attached to, and folly drops
/// empty ones rather than letting them consume a queue slot
/// (`AsyncFdSocket.cpp:356-366`).
#[cfg(unix)]
pub(crate) fn recv_with_fds(
    socket: RawFd,
    buf: &mut [MaybeUninit<u8>],
    control: &mut [MaybeUninit<u8>],
) -> io::Result<(usize, Ancillary)> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    // SAFETY: as in `send_with_fds`.
    let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
    message.msg_iov = &raw mut iov;
    message.msg_iovlen = 1;
    message.msg_control = control.as_mut_ptr().cast();
    message.msg_controllen = control.len() as _;

    // `MSG_CMSG_CLOEXEC` closes the window between the descriptor arriving and
    // this process taking ownership of it: without it a concurrent `exec`
    // leaks it into the child. Darwin has no such flag, so there the window
    // stays open and each descriptor is marked close-on-exec below instead —
    // an `exec` racing the `recvmsg` still leaks on macOS.
    // SAFETY: `message` is fully initialized and its buffers outlive the call.
    let read = unsafe { libc::recvmsg(socket, &raw mut message, RECV_FLAGS) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut fds = Vec::new();
    let end = message.msg_control as usize + message.msg_controllen as usize;
    // SAFETY: the cmsg walk is the documented `CMSG_FIRSTHDR`/`CMSG_NXTHDR`
    // idiom over a buffer the kernel just filled and bounded by
    // `msg_controllen`.
    unsafe {
        let mut header = libc::CMSG_FIRSTHDR(&raw const message);
        while !header.is_null() {
            if (*header).cmsg_level == libc::SOL_SOCKET && (*header).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(header);
                let bytes = ((*header).cmsg_len as usize)
                    .saturating_sub(libc::CMSG_LEN(0) as usize)
                    .min(end.saturating_sub(data as usize));
                let count = bytes / std::mem::size_of::<RawFd>();
                let data = data.cast::<RawFd>();
                for index in 0..count {
                    let fd = OwnedFd::from_raw_fd(std::ptr::read_unaligned(data.add(index)));
                    #[cfg(not(target_os = "linux"))]
                    libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
                    fds.push(fd);
                }
            }
            header = libc::CMSG_NXTHDR(&raw const message, header);
        }
    }
    if message.msg_flags & libc::MSG_CTRUNC != 0 {
        // The kernel dropped whatever did not fit or found no free slot. folly
        // fails the read here, closing the connection, and leaks the
        // descriptors that did arrive (`AsyncFdSocket.cpp:335-341`).
        return Ok((read as usize, Ancillary::Truncated));
    }
    Ok((read as usize, Ancillary::Whole(fds)))
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Read;
    use std::io::Write;
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    fn recv(socket: RawFd, buf: &mut [u8]) -> io::Result<(usize, Vec<OwnedFd>)> {
        let uninit = unsafe { &mut *(std::ptr::from_mut(buf) as *mut [MaybeUninit<u8>]) };
        match recv_with_fds(socket, uninit, Control::new().as_mut())? {
            (read, Ancillary::Whole(fds)) => Ok((read, fds)),
            (_, Ancillary::Truncated) => panic!("room for every descriptor"),
        }
    }

    #[test]
    fn the_sequence_counts_descriptors_not_messages() {
        assert_eq!(advance_seq(0, 1), 1);
        assert_eq!(advance_seq(1, 3), 4);
        assert_eq!(advance_seq(4, 0), 4);
    }

    #[test]
    fn the_sequence_wraps_to_zero() {
        assert_eq!(advance_seq(i64::MAX, 1), 0);
        assert_eq!(advance_seq(i64::MAX - 1, 5), 0);
        assert!(advance_seq(i64::MAX, 1) > NO_SEQ_NUM);
    }

    #[test]
    fn descriptors_cross_a_socket_pair() {
        let (left, right) = UnixStream::pair().expect("socketpair");
        let (read_end, write_end) = UnixStream::pair().expect("payload pair");

        let sent = send_with_fds(
            left.as_raw_fd(),
            b"x",
            &[read_end.as_fd(), write_end.as_fd()],
        )
        .expect("send");
        assert_eq!(sent, 1);

        let mut buf = [0u8; 8];
        let (read, fds) = recv(right.as_raw_fd(), &mut buf).expect("recv");
        assert_eq!(&buf[..read], b"x");
        assert_eq!(fds.len(), 2);

        // Writing into the received copy of `write_end` must be readable from
        // the original `read_end`, which it only is if the descriptor really
        // was duplicated across.
        let mut received_write =
            std::mem::ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fds[1].as_raw_fd()) });
        received_write.write_all(b"hello").expect("write");
        let mut echoed = [0u8; 5];
        let mut original = &read_end;
        original.read_exact(&mut echoed).expect("read");
        assert_eq!(&echoed, b"hello");
    }

    #[test]
    fn a_truncated_read_closes_the_descriptors_it_delivered() {
        let (left, right) = UnixStream::pair().expect("socketpair");
        let (reader, writer) = UnixStream::pair().expect("a pair to watch for EOF");
        send_with_fds(left.as_raw_fd(), b"x", &[writer.as_fd(); 5]).expect("send");
        drop(writer);

        let sentinels: Vec<_> = (0..3)
            .map(|_| UnixStream::pair().expect("a sentinel").0)
            .collect();
        let mut control = Control::new();
        let room_for_two =
            unsafe { libc::CMSG_SPACE(2 * std::mem::size_of::<RawFd>() as u32) } as usize;
        let (slots, _) =
            control.0[room_for_two..].as_chunks_mut::<{ std::mem::size_of::<RawFd>() }>();
        for (slot, sentinel) in slots.iter_mut().zip(&sentinels) {
            *slot = sentinel.as_raw_fd().to_ne_bytes().map(MaybeUninit::new);
        }
        let mut buf = [MaybeUninit::uninit(); 8];
        let (read, ancillary) =
            recv_with_fds(right.as_raw_fd(), &mut buf, &mut control.0[..room_for_two])
                .expect("room for two of five descriptors");
        assert_eq!(read, 1);
        assert!(matches!(ancillary, Ancillary::Truncated));

        for sentinel in &sentinels {
            assert_ne!(
                unsafe { libc::fcntl(sentinel.as_raw_fd(), libc::F_GETFD) },
                -1,
                "a number past the ancillary data recvmsg wrote was closed"
            );
        }
        if cfg!(any(target_os = "linux", target_os = "android")) {
            reader.set_nonblocking(true).expect("nonblocking");
            assert_eq!(
                (&reader)
                    .read(&mut [0u8; 1])
                    .expect("every copy of the writer is closed"),
                0
            );
        }
    }

    #[test]
    fn descriptors_need_a_byte_to_ride_on() {
        let (left, _right) = UnixStream::pair().expect("socketpair");
        let (spare, _) = UnixStream::pair().expect("spare");
        let error =
            send_with_fds(left.as_raw_fd(), b"", &[spare.as_fd()]).expect_err("empty payload");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn the_kernel_alone_limits_the_descriptors_in_a_message() {
        let (left, right) = UnixStream::pair().expect("socketpair");
        let (spare, _) = UnixStream::pair().expect("spare");
        let error = send_with_fds(
            left.as_raw_fd(),
            b"x",
            &vec![spare.as_fd(); MAX_FDS_RECEIVED + 1],
        )
        .expect_err("one past the kernel's limit");
        assert_eq!(error.raw_os_error(), Some(libc::EINVAL));
        right.set_nonblocking(true).expect("nonblocking");
        assert_eq!(
            (&right)
                .read(&mut [0u8; 1])
                .expect_err("the refused message wrote nothing")
                .kind(),
            io::ErrorKind::WouldBlock
        );

        let sent = send_with_fds(
            left.as_raw_fd(),
            b"x",
            &vec![spare.as_fd(); MAX_FDS_RECEIVED],
        )
        .expect("the kernel's limit");
        assert_eq!(sent, 1);
    }

    #[test]
    fn a_plain_read_reports_no_descriptors() {
        use std::io::Write;

        let (mut left, right) = UnixStream::pair().expect("socketpair");
        left.write_all(b"plain").expect("write");
        let mut buf = [0u8; 8];
        let (read, fds) = recv(right.as_raw_fd(), &mut buf).expect("recv");
        assert_eq!(&buf[..read], b"plain");
        assert!(fds.is_empty());
    }
}
