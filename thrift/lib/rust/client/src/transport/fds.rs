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
#[cfg(unix)]
use std::pin::Pin;
use std::task::Context;
use std::task::Poll;

#[cfg(unix)]
use tokio::io::AsyncRead;
#[cfg(unix)]
use tokio::io::AsyncWrite;
#[cfg(unix)]
use tokio::io::ReadBuf;

use crate::io::Stream;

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
    let control_len = unsafe { libc::CMSG_SPACE(payload) } as usize;
    let mut control: Vec<MaybeUninit<libc::cmsghdr>> =
        vec![MaybeUninit::zeroed(); control_len.div_ceil(std::mem::size_of::<libc::cmsghdr>())];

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
    message.msg_controllen = control_len as _;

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

#[cfg(unix)]
const UNPAIRED: &str = "received file descriptors can no longer be paired with their replies";

#[cfg(unix)]
pub(crate) struct FdSocket {
    pub(crate) socket: tokio::net::UnixStream,
    received: Received,
    received_seq: Option<i64>,
    sent_seq: i64,
    /// TLS records taken out of rustls, written before anything it still
    /// holds. They end where the frame carrying `unsent_fds` does, and C++
    /// sends descriptors with the write that ends their frame
    /// (`RocketServerConnection.cpp:251-255`).
    unsent: bytes::Bytes,
    unsent_fds: Option<std::sync::Arc<Vec<Fd>>>,
}

#[cfg(unix)]
enum Received {
    Kept(std::collections::VecDeque<Ancillary>),
    Closed,
}

#[cfg(unix)]
impl FdSocket {
    pub(crate) fn new(socket: tokio::net::UnixStream) -> Self {
        FdSocket {
            socket,
            received: Received::Kept(std::collections::VecDeque::new()),
            received_seq: Some(0),
            sent_seq: 0,
            unsent: bytes::Bytes::new(),
            unsent_fds: None,
        }
    }

    fn poll_send_unsent(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        use bytes::Buf;

        while !self.unsent.is_empty() {
            let unsent = self.unsent.clone();
            let written = match self.unsent_fds.clone() {
                Some(fds) => std::task::ready!(self.poll_send_with_fds(cx, &unsent, &fds))
                    .map_err(FdsNotSent::into_error)?,
                None => std::task::ready!(Pin::new(&mut self.socket).poll_write(cx, &unsent))?,
            };
            if written == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.unsent_fds = None;
            self.unsent.advance(written);
        }
        Poll::Ready(Ok(()))
    }

    fn poll_send_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &[Fd],
    ) -> Poll<Result<usize, FdsNotSent>> {
        use std::os::fd::AsFd;
        use std::os::fd::AsRawFd;

        let raw = self.socket.as_raw_fd();
        let borrowed: Vec<_> = fds.iter().map(AsFd::as_fd).collect();
        loop {
            std::task::ready!(self.socket.poll_write_ready(cx)).map_err(FdsNotSent::Failed)?;
            let attempt = self.socket.try_io(tokio::io::Interest::WRITABLE, || {
                send_with_fds(raw, buf, &borrowed)
            });
            match attempt {
                Ok(written) => return Poll::Ready(Ok(written)),
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Poll::Ready(Err(FdsNotSent::of(error))),
            }
        }
    }

    pub(crate) fn claim_send_seq(&mut self, count: usize) -> i64 {
        let seq = self.sent_seq;
        self.sent_seq = advance_seq(seq, count);
        seq
    }

    fn unclaim_send_seq(&mut self, seq: i64) {
        self.sent_seq = seq;
    }

    pub(crate) fn take_received(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<Fd>, String> {
        let Received::Kept(received) = &mut self.received else {
            return Ok(Vec::new());
        };
        let Some(mut seq) = self.received_seq else {
            return Err(UNPAIRED.to_owned());
        };
        // A reply nobody waits for any more, a timed-out call's, is dropped
        // unread with its batch still here. C++ drops one the same way without
        // popping the batch, and every reply's descriptors after it are off by
        // one (`RocketClient.cpp:456-461`).
        while seq < expected_seq
            && let Some(older) = received.pop_front()
        {
            let Ancillary::Whole(fds) = older else {
                self.received_seq = None;
                return Err(format!(
                    "the file descriptors numbered {seq} were truncated and no reply \
                     claimed them, so the ones after them can't be numbered"
                ));
            };
            seq = advance_seq(seq, fds.len());
        }
        self.received_seq = Some(seq);
        let batch = if seq == expected_seq {
            received.pop_front()
        } else {
            None
        };
        let Some(batch) = batch else {
            return Err(match received.front() {
                Some(_) => format!(
                    "a reply claimed {expected_count} file descriptors with sequence \
                     number {expected_seq}, but the next to arrive are numbered {seq}"
                ),
                None => format!(
                    "a reply claimed {expected_count} file descriptors with sequence \
                     number {expected_seq}, but none had arrived"
                ),
            });
        };
        self.received_seq = Some(advance_seq(expected_seq, expected_count));
        match batch {
            Ancillary::Whole(fds) if fds.len() == expected_count => Ok(fds),
            Ancillary::Whole(fds) => Err(format!(
                "got {} file descriptors with sequence number {seq}, but expected \
                 {expected_count}",
                fds.len()
            )),
            Ancillary::Truncated => Err(format!(
                "the kernel dropped some of the {expected_count} file descriptors \
                 numbered {expected_seq}"
            )),
        }
    }
}

#[cfg(unix)]
impl AsyncRead for FdSocket {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use std::os::fd::AsRawFd;

        let this = self.get_mut();
        let raw = this.socket.as_raw_fd();
        loop {
            if this.received_seq.is_none() {
                return Poll::Ready(Err(io::Error::new(io::ErrorKind::InvalidData, UNPAIRED)));
            }
            std::task::ready!(this.socket.poll_read_ready(cx))?;
            // `try_io` is what clears tokio's readiness on `WouldBlock`; doing
            // the syscall outside it would spin.
            let mut control = Control::new();
            let attempt = this.socket.try_io(tokio::io::Interest::READABLE, || {
                // SAFETY: `recvmsg` only writes into the buffer, so no byte
                // the `ReadBuf` already holds as initialized is unmade by it.
                recv_with_fds(raw, unsafe { buf.unfilled_mut() }, control.as_mut())
            });
            match attempt {
                Ok((read, ancillary)) => {
                    if !matches!(&ancillary, Ancillary::Whole(fds) if fds.is_empty())
                        && let Received::Kept(received) = &mut this.received
                    {
                        received.push_back(ancillary);
                    }
                    // SAFETY: `recvmsg` wrote `read` bytes into the unfilled
                    // region, so exactly that many are now initialized.
                    unsafe { buf.assume_init(read) };
                    buf.advance(read);
                    return Poll::Ready(Ok(()));
                }
                #[cfg(target_vendor = "apple")]
                Err(error) if error.raw_os_error() == Some(libc::EMFILE) => {
                    if let Received::Kept(received) = &mut this.received {
                        received.push_back(Ancillary::Truncated);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
    }
}

#[cfg(unix)]
impl AsyncWrite for FdSocket {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send_unsent(cx))?;
        Pin::new(&mut this.socket).poll_shutdown(cx)
    }
}

#[derive(Debug)]
pub(crate) enum FdsNotSent {
    Refused(io::Error),
    Failed(io::Error),
}

impl FdsNotSent {
    fn of(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected => FdsNotSent::Failed(error),
            _ => FdsNotSent::Refused(error),
        }
    }

    #[cfg(unix)]
    fn into_error(self) -> io::Error {
        match self {
            FdsNotSent::Refused(error) | FdsNotSent::Failed(error) => error,
        }
    }
}

impl Stream {
    pub(crate) fn close_received_fds(&mut self) {
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.received = Received::Closed,
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner.get_mut().0.received = Received::Closed,
            _ => {}
        }
    }
}

pub(crate) trait SendFds {
    fn poll_write_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &std::sync::Arc<Vec<Fd>>,
    ) -> Poll<Result<usize, FdsNotSent>>;

    fn passes_fds(&self) -> bool;

    fn claim_fd_seq(&mut self, count: usize) -> Option<i64>;

    fn unclaim_fd_seq(&mut self, seq: i64);

    fn take_received_fds(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<Fd>, String>;
}

impl SendFds for Stream {
    fn poll_write_with_fds(
        &mut self,
        cx: &mut Context<'_>,
        buf: &[u8],
        fds: &std::sync::Arc<Vec<Fd>>,
    ) -> Poll<Result<usize, FdsNotSent>> {
        #[cfg(not(unix))]
        let _ = (&cx, buf, fds);
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.poll_send_with_fds(cx, buf, fds),
            #[cfg(unix)]
            Stream::UnixTls(inner) => {
                poll_seal_with_fds(inner, cx, buf, fds).map_err(FdsNotSent::Failed)
            }
            _ => Poll::Ready(Err(FdsNotSent::of(io::Error::new(
                io::ErrorKind::Unsupported,
                "file descriptors can only be passed over a unix socket",
            )))),
        }
    }

    #[cfg(unix)]
    fn passes_fds(&self) -> bool {
        matches!(self, Stream::Unix(_) | Stream::UnixTls(_))
    }

    #[cfg(not(unix))]
    fn passes_fds(&self) -> bool {
        false
    }

    fn claim_fd_seq(&mut self, count: usize) -> Option<i64> {
        #[cfg(not(unix))]
        let _ = count;
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => Some(inner.claim_send_seq(count)),
            #[cfg(unix)]
            Stream::UnixTls(inner) => Some(inner.get_mut().0.claim_send_seq(count)),
            _ => None,
        }
    }

    fn unclaim_fd_seq(&mut self, seq: i64) {
        #[cfg(not(unix))]
        let _ = seq;
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.unclaim_send_seq(seq),
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner.get_mut().0.unclaim_send_seq(seq),
            _ => {}
        }
    }

    fn take_received_fds(
        &mut self,
        expected_count: usize,
        expected_seq: i64,
    ) -> Result<Vec<Fd>, String> {
        #[cfg(not(unix))]
        let _ = (expected_count, expected_seq);
        match self {
            #[cfg(unix)]
            Stream::Unix(inner) => inner.take_received(expected_count, expected_seq),
            #[cfg(unix)]
            Stream::UnixTls(inner) => inner
                .get_mut()
                .0
                .take_received(expected_count, expected_seq),
            _ => Err(
                "a reply carried file descriptors over a transport that cannot have \
                 sent any"
                    .to_owned(),
            ),
        }
    }
}

#[cfg(unix)]
fn poll_seal_with_fds(
    inner: &mut tokio_rustls::client::TlsStream<FdSocket>,
    cx: &mut Context<'_>,
    buf: &[u8],
    fds: &std::sync::Arc<Vec<Fd>>,
) -> Poll<io::Result<usize>> {
    let (socket, connection) = inner.get_mut();
    std::task::ready!(socket.poll_send_unsent(cx))?;
    let mut records = Vec::new();
    while connection.wants_write() {
        connection.write_tls(&mut records)?;
    }
    let accepted = io::Write::write(&mut connection.writer(), buf)?;
    while connection.wants_write() {
        connection.write_tls(&mut records)?;
    }
    socket.unsent = records.into();
    socket.unsent_fds = Some(std::sync::Arc::clone(fds));
    if let Poll::Ready(Err(error)) = socket.poll_send_unsent(cx) {
        return Poll::Ready(Err(error));
    }
    Poll::Ready(Ok(accepted))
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

    #[cfg(unix)]
    fn pipe_holding(contents: &str) -> Fd {
        use std::io::Write;

        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        writer.write_all(contents.as_bytes()).expect("the contents");
        reader.into()
    }

    #[cfg(unix)]
    fn read_all(fds: Vec<Fd>) -> Vec<String> {
        use std::io::Read;

        fds.into_iter()
            .map(|fd| {
                let mut contents = String::new();
                std::fs::File::from(fd)
                    .read_to_string(&mut contents)
                    .expect("a pipe's contents");
                contents
            })
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tls_descriptors_ride_the_records_that_end_their_frame() {
        use std::io::Read;
        use std::os::fd::AsRawFd;
        use std::sync::Arc;

        use rcgen::BasicConstraints;
        use rcgen::CertificateParams;
        use rcgen::CertifiedIssuer;
        use rcgen::IsCa;
        use rcgen::KeyPair;
        use rustls::pki_types::PrivatePkcs8KeyDer;
        use rustls::pki_types::ServerName;

        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root = CertifiedIssuer::self_signed(params, KeyPair::generate().expect("a root key"))
            .expect("the root signs itself");
        let key = KeyPair::generate().expect("a leaf key");
        let leaf = CertificateParams::new(["peer.test".to_owned()])
            .expect("a DNS SAN")
            .signed_by(&key, &root)
            .expect("the root signs the leaf");
        let provider = crate::tls::crypto_provider();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(root.der().clone())
            .expect("the root is a trust anchor");
        let connector = tokio_rustls::TlsConnector::from(Arc::new(
            rustls::ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .expect("the provider supports rustls' default protocol versions")
                .with_root_certificates(roots)
                .with_no_client_auth(),
        ));
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .expect("the provider supports rustls' default protocol versions")
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
                )
                .expect("the leaf and its key match"),
        ));

        let (client, server) = tokio::net::UnixStream::pair().expect("a socket pair");
        let send_buffer: libc::c_int = 4096;
        // SAFETY: `send_buffer` outlives the call and its size is passed with it.
        let shrunk = unsafe {
            libc::setsockopt(
                client.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_SNDBUF,
                (&raw const send_buffer).cast(),
                std::mem::size_of_val(&send_buffer) as libc::socklen_t,
            )
        };
        assert_eq!(shrunk, 0, "{}", io::Error::last_os_error());
        let name = ServerName::try_from("peer.test").expect("a server name");
        let (client, server) = tokio::join!(
            connector.connect(name, FdSocket::new(client)),
            acceptor.accept(server)
        );
        let mut stream = Stream::UnixTls(Box::new(client.expect("the client handshakes")));
        let (server, mut session) = server.expect("the server handshakes").into_inner();

        let prefix = vec![b'p'; 1 << 20];
        let first = vec![b'1'; 100];
        let second = vec![b'2'; 100];
        let one = Arc::new(vec![pipe_holding("one")]);
        let two = Arc::new(vec![pipe_holding("two")]);

        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut accepted = 0;
        while let Poll::Ready(written) =
            Pin::new(&mut stream).poll_write(&mut cx, &prefix[accepted..])
        {
            accepted += written.expect("the prefix is written");
        }
        assert!(
            matches!(
                stream.poll_write_with_fds(&mut cx, &first, &one),
                Poll::Ready(Ok(written)) if written == first.len()
            ),
            "rustls takes the first frame behind the records it still holds"
        );
        assert!(
            stream
                .poll_write_with_fds(&mut cx, &second, &two)
                .is_pending(),
            "the second frame waits until the first frame's records are out"
        );

        let expected = accepted + first.len() + second.len();
        let reader = tokio::spawn(async move {
            let mut control = Control::new();
            let mut buf = vec![0u8; 64 * 1024];
            let mut plaintext = Vec::new();
            let mut batches = Vec::new();
            while plaintext.len() < expected {
                server.readable().await.expect("the socket polls");
                // SAFETY: `buf` is initialized, so viewing it as possibly
                // uninitialized hides nothing `recv_with_fds` could rely on.
                let uninit = unsafe {
                    &mut *(std::ptr::from_mut(&mut buf[..]) as *mut [std::mem::MaybeUninit<u8>])
                };
                let (read, fds) = match server.try_io(tokio::io::Interest::READABLE, || {
                    recv_with_fds(server.as_raw_fd(), uninit, control.as_mut())
                }) {
                    Ok((read, Ancillary::Whole(fds))) => (read, fds),
                    Ok((_, Ancillary::Truncated)) => {
                        panic!("room for every descriptor")
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
                    Err(error) => panic!("the server's read failed: {error}"),
                };
                assert_ne!(read, 0, "the client hung up early");
                if !fds.is_empty() {
                    batches.push((plaintext.len(), fds));
                }
                let mut records = &buf[..read];
                while !records.is_empty() {
                    session.read_tls(&mut records).expect("the records buffer");
                    session.process_new_packets().expect("the records decrypt");
                    let mut chunk = [0u8; 16 * 1024];
                    loop {
                        match session.reader().read(&mut chunk) {
                            Ok(0) => panic!("the client closed the session early"),
                            Ok(count) => plaintext.extend_from_slice(&chunk[..count]),
                            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                            Err(error) => panic!("the plaintext reads: {error}"),
                        }
                    }
                }
            }
            (plaintext, batches)
        });

        let written = std::future::poll_fn(|cx| stream.poll_write_with_fds(cx, &second, &two))
            .await
            .expect("the second frame is written");
        assert_eq!(written, second.len());
        std::future::poll_fn(|cx| Pin::new(&mut stream).poll_flush(cx))
            .await
            .expect("everything is flushed");
        let (plaintext, batches) = reader.await.expect("the server's reader");

        assert!(
            plaintext == [&prefix[..accepted], &first[..], &second[..]].concat(),
            "the server reads every byte in order"
        );
        let [(before_one, one), (before_two, two)] =
            <[_; 2]>::try_from(batches).expect("one batch per frame, each in its own read");
        assert!(before_one < accepted + first.len(), "{before_one}");
        assert!(before_two < expected, "{before_two}");
        assert_eq!(read_all(one), ["one"]);
        assert_eq!(read_all(two), ["two"]);
    }
}
