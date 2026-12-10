/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

import Darwin
import Foundation
import SwiftProtobuf

public struct FSKitRpcError: Error, Equatable {
  public let errnoValue: Int32
}

private protocol FSKitRpcMutation: SwiftProtobuf.Message {
  var startDeadlineUptimeNanos: UInt64 { get set }
}

extension EdenFSKitRpcSetAttributesRequest: FSKitRpcMutation {}
extension EdenFSKitRpcWriteRequest: FSKitRpcMutation {}
extension EdenFSKitRpcCreateRequest: FSKitRpcMutation {}
extension EdenFSKitRpcSymlinkRequest: FSKitRpcMutation {}
extension EdenFSKitRpcRemoveRequest: FSKitRpcMutation {}
extension EdenFSKitRpcRenameRequest: FSKitRpcMutation {}

public final class FSKitRpcClient: @unchecked Sendable {
  private final class Pending {
    // A synchronous caller blocks here until the reader thread signals it.
    // ast-grep-ignore: common/swift/discourage-dispatch-semaphore
    let semaphore = DispatchSemaphore(value: 0)
    let lateReply: ((Int32, Data) -> Void)?
    /// Where the reader delivers raw response bytes, when the caller supplied
    /// a buffer. The caller owns the buffer; `claimed` marks the window in
    /// which the reader is writing into it, and a timed-out caller must keep
    /// waiting through that window instead of invalidating the buffer.
    var rawDestination: UnsafeMutableRawBufferPointer?
    var rawBytesRead = 0
    var claimed = false
    var error: Int32 = 0
    var payload = Data()
    var completed = false
    var timedOut = false

    init(lateReply: ((Int32, Data) -> Void)?) {
      self.lateReply = lateReply
    }
  }

  /// Reads the socket for the reader thread, the only thread that uses it.
  /// One receive takes whatever the socket holds, so a reply that has arrived
  /// in full costs one receive.
  ///
  /// This never sleeps in a receive. It waits in kevent() and receives with
  /// MSG_DONTWAIT, because on macOS a blocking read() that enters the kernel
  /// during a shutdown() of the socket or of its peer can miss the wake-up and
  /// stay blocked.
  private final class SocketReader {
    private static let bufferSize = 16 << 10
    private let fd: Int32
    /// A kqueue that keeps its EVFILT_READ registration for the socket, where
    /// poll() sets one up on every call.
    private let queue: Int32
    private let buffer: UnsafeMutableRawPointer
    private var begin = 0
    private var end = 0
    private var starved = false

    init?(fd: Int32) {
      let queue = kqueue()
      guard queue >= 0 else { return nil }
      var change = kevent(
        ident: UInt(fd), filter: Int16(EVFILT_READ), flags: UInt16(EV_ADD),
        fflags: 0, data: 0, udata: nil)
      while kevent(queue, &change, 1, nil, 0, nil) < 0 {
        guard errno == EINTR else {
          close(queue)
          return nil
        }
      }
      self.fd = fd
      self.queue = queue
      buffer = .allocate(byteCount: Self.bufferSize, alignment: 1)
    }

    deinit {
      close(queue)
      buffer.deallocate()
    }

    /// Reads a header or a payload. `frameStart` says that these are the first
    /// bytes of a frame. Returns nil at the end of the stream or on an error.
    func readExactly(_ count: Int, frameStart: Bool) -> Data? {
      var bytes = [UInt8](repeating: 0, count: count)
      let complete = bytes.withUnsafeMutableBytes {
        fill($0, frameStart: frameStart)
      }
      return complete ? Data(bytes) : nil
    }

    /// Reads raw response bytes. What the buffer holds of them is copied, and
    /// the rest is received straight into `destination`.
    func readExactly(
      into destination: UnsafeMutableRawBufferPointer, count: Int
    ) -> Bool {
      guard let base = destination.baseAddress else { return count == 0 }
      var offset = min(count, end - begin)
      if offset > 0 {
        memcpy(base, buffer + begin, offset)
        begin += offset
      }
      while offset < count {
        let received = receiveSome(
          base + offset, count - offset, waitFirst: starved)
        guard received > 0 else { return false }
        offset += received
      }
      return true
    }

    func discardExactly(_ count: Int) -> Bool {
      let buffered = min(count, end - begin)
      begin += buffered
      var remaining = count - buffered
      guard remaining > 0 else { return true }
      var scratch = [UInt8](repeating: 0, count: min(remaining, 64 << 10))
      while remaining > 0 {
        let want = min(remaining, scratch.count)
        let received = receiveSome(&scratch, want, waitFirst: starved)
        guard received > 0 else { return false }
        remaining -= received
      }
      return true
    }

    private func fill(
      _ destination: UnsafeMutableRawBufferPointer, frameStart: Bool
    ) -> Bool {
      if frameStart {
        starved = false
      }
      guard let base = destination.baseAddress else { return true }
      var offset = 0
      while offset < destination.count {
        if begin == end {
          // Between frames the socket is usually empty, and inside a frame the
          // rest is usually there. Once a receive inside a frame found
          // nothing, the peer is slower than this thread, and the rest of that
          // frame waits first too.
          let waitFirst = (frameStart && offset == 0) || starved
          let wanted = destination.count - offset
          // A remainder as large as the buffer goes straight to its
          // destination.
          if wanted >= Self.bufferSize {
            let received = receiveSome(
              base + offset, wanted, waitFirst: waitFirst)
            guard received > 0 else { return false }
            offset += received
            continue
          }
          let received = receiveSome(
            buffer, Self.bufferSize, waitFirst: waitFirst)
          guard received > 0 else { return false }
          begin = 0
          end = received
        }
        let copied = min(destination.count - offset, end - begin)
        memcpy(base + offset, buffer + begin, copied)
        begin += copied
        offset += copied
      }
      return true
    }

    /// Receives at least one byte, or returns 0 at the end of the stream or on
    /// an error. Waits before the first receive when `waitFirst` is set, and
    /// after every receive that found nothing.
    private func receiveSome(
      _ destination: UnsafeMutableRawPointer, _ count: Int, waitFirst: Bool
    ) -> Int {
      var waitFirst = waitFirst
      while true {
        if waitFirst && !waitUntilReadable() { return 0 }
        let result = recv(fd, destination, count, MSG_DONTWAIT)
        if result >= 0 { return result }
        if errno == EAGAIN {
          starved = true
          waitFirst = true
        } else if errno != EINTR {
          return 0
        }
      }
    }

    private func waitUntilReadable() -> Bool {
      var event = kevent()
      while kevent(queue, nil, 0, &event, 1, nil) < 0 {
        guard errno == EINTR else { return false }
      }
      return true
    }
  }

  private let fd: Int32
  private let sendLock = NSLock()
  private let pendingLock = NSLock()
  private let shutdownLock = NSLock()
  private let readerDone = DispatchGroup()
  private var readerThread: Thread?
  private var pending: [UInt64: Pending] = [:]
  private var nextRequestID: UInt64 = 1
  private var lost = false
  private var isShutdown = false
  /// Guarded by `shutdownLock`. Once set, the reader no longer reads `fd`.
  private var readLoopEnded = false
  /// Guarded by `sendLock`, so that no sender writes to a descriptor number
  /// that was closed and may since belong to another file.
  private var closed = false
  /// Guards `notificationHandler` and `heldNotifications`.
  private let notificationLock = NSLock()
  private var notificationHandler: ((FSKitRpcOpcode, Data) -> Void)?
  /// Notifications that the reader took while no handler was set, oldest
  /// first. The reader starts in `init`, before the owner can set
  /// `onNotification`, and a batch that is dropped is never acknowledged.
  /// Nothing held is acknowledged either, so the daemon ends the session at
  /// the deadline of its next fence if no handler is set by then.
  private var heldNotifications: [(opcode: FSKitRpcOpcode, payload: Data)] = []

  public private(set) var negotiatedFeatures: UInt64 = 0
  public private(set) var maximumFrameBytes = UInt32(fskitRpcMaximumFrameBytes)
  public private(set) var maximumReadBytes = UInt32(fskitRpcMaximumReadBytes)
  public private(set) var maximumWriteBytes = UInt32(fskitRpcMaximumWriteBytes)

  /// Setting a handler hands it the held notifications first, in order and on
  /// the calling thread. The reader thread calls it for later ones. No lock of
  /// the client is held during a call, so the handler may call `shutdown()`.
  public var onNotification: ((FSKitRpcOpcode, Data) -> Void)? {
    get {
      notificationLock.lock()
      defer { notificationLock.unlock() }
      return notificationHandler
    }
    set {
      notificationLock.lock()
      defer { notificationLock.unlock() }
      guard let newValue else {
        notificationHandler = nil
        return
      }
      // No handler is set until nothing is held, so the reader holds what it
      // takes meanwhile and hands over nothing newer before these.
      while !heldNotifications.isEmpty {
        let held = heldNotifications
        heldNotifications.removeAll()
        notificationLock.unlock()
        for notification in held {
          newValue(notification.opcode, notification.payload)
        }
        notificationLock.lock()
      }
      notificationHandler = newValue
    }
  }

  public convenience init(socketPath: String) throws {
    let socket = Darwin.socket(AF_UNIX, SOCK_STREAM, 0)
    guard socket >= 0 else { throw FSKitRpcError(errnoValue: errno) }
    do {
      try Self.connect(socket: socket, path: socketPath)
    } catch {
      close(socket)
      throw error
    }
    try self.init(fileDescriptor: socket, performHello: true)
  }

  /// `sendTimeout` ends the session when a write makes no progress for that
  /// long, as the daemon's send timeout does. The default is the default
  /// request timeout.
  init(
    fileDescriptor: Int32, performHello: Bool, sendTimeout: TimeInterval = 120
  ) throws {
    fd = fileDescriptor
    var enabled: Int32 = 1
    setsockopt(
      fd, SOL_SOCKET, SO_NOSIGPIPE, &enabled,
      socklen_t(MemoryLayout<Int32>.size))
    var sendDeadline = timeval(
      tv_sec: Int(sendTimeout),
      tv_usec: Int32(sendTimeout.truncatingRemainder(dividingBy: 1) * 1e6))
    setsockopt(
      fd, SOL_SOCKET, SO_SNDTIMEO, &sendDeadline,
      socklen_t(MemoryLayout<timeval>.size))
    // Darwin's unix-socket buffers default to 8KiB; bulk frames carry up to
    // 1MiB of raw bytes and would otherwise drain in ~8KiB wakeup cycles.
    // Best effort; the protocol tolerates any buffer size.
    var bufferBytes: Int32 = 1 << 20
    setsockopt(
      fd, SOL_SOCKET, SO_SNDBUF, &bufferBytes,
      socklen_t(MemoryLayout<Int32>.size))
    setsockopt(
      fd, SOL_SOCKET, SO_RCVBUF, &bufferBytes,
      socklen_t(MemoryLayout<Int32>.size))

    let completion = readerDone
    completion.enter()
    let thread = Thread { [weak self] in
      defer { completion.leave() }
      self?.runReader()
    }
    thread.name = "edenfskit-rpc-reader"
    // The reader completes every synchronous filesystem operation; default
    // QoS would let the scheduler park it on efficiency cores and lengthen
    // each reply wakeup.
    thread.qualityOfService = .userInitiated
    readerThread = thread
    thread.start()

    if performHello {
      do {
        try hello()
      } catch {
        shutdown()
        throw error
      }
    }
  }

  deinit {
    shutdown()
  }

  public func ping(timeout: TimeInterval = 120) throws {
    _ = try call(
      .ping, request: EdenFSKitRpcPingRequest(),
      response: EdenFSKitRpcPingResponse.self, timeout: timeout)
  }

  public func call<Request: SwiftProtobuf.Message, Response: SwiftProtobuf.Message>(
    _ opcode: FSKitRpcOpcode,
    request: Request,
    response: Response.Type,
    timeout: TimeInterval = 120,
    lateReply: ((Int32, Data) -> Void)? = nil
  ) throws -> Response {
    let result = try call(
      opcode, request: request, timeout: timeout, lateReply: lateReply)
    return try Response(serializedData: result.payload)
  }

  /// Issue a request whose raw bytes ride after the Protobuf payload
  /// (version 1: Write).
  public func call<Request: SwiftProtobuf.Message, Response: SwiftProtobuf.Message>(
    _ opcode: FSKitRpcOpcode,
    request: Request,
    raw: Data,
    response: Response.Type,
    timeout: TimeInterval = 120
  ) throws -> Response {
    guard raw.count <= Int(maximumWriteBytes) else {
      throw FSKitRpcError(errnoValue: E2BIG)
    }
    let result = try call(
      opcode, request: request, raw: raw, timeout: timeout, lateReply: nil)
    return try Response(serializedData: result.payload)
  }

  /// Issue a request whose response carries raw bytes after the Protobuf
  /// payload (version 1: Read). The reader thread copies them straight into
  /// `destination`; the returned count is the number of raw bytes received.
  public func callWithRawResponse<
    Request: SwiftProtobuf.Message, Response: SwiftProtobuf.Message
  >(
    _ opcode: FSKitRpcOpcode,
    request: Request,
    response: Response.Type,
    into destination: UnsafeMutableRawBufferPointer,
    timeout: TimeInterval = 120
  ) throws -> (response: Response, rawBytes: Int) {
    let result = try call(
      opcode, request: request, rawDestination: destination, timeout: timeout,
      lateReply: nil)
    return (try Response(serializedData: result.payload), result.rawBytes)
  }

  public func sendOneWay<Request: SwiftProtobuf.Message>(
    _ opcode: FSKitRpcOpcode, request: Request
  ) throws {
    try sendUntracked(.request, opcode: opcode, request: request)
  }

  public func sendAcknowledgement<Request: SwiftProtobuf.Message>(
    _ opcode: FSKitRpcOpcode, request: Request
  ) throws {
    try sendUntracked(.acknowledgement, opcode: opcode, request: request)
  }

  private func sendUntracked<Request: SwiftProtobuf.Message>(
    _ kind: FSKitRpcFrameKind, opcode: FSKitRpcOpcode, request: Request
  ) throws {
    let payload = try request.serializedData()
    guard payload.count <= Int(maximumFrameBytes) - fskitRpcFrameHeaderSize else {
      throw FSKitRpcError(errnoValue: E2BIG)
    }
    pendingLock.lock()
    let connectionLost = lost
    pendingLock.unlock()
    guard !connectionLost else { throw FSKitRpcError(errnoValue: EIO) }
    try send(
      header: FSKitRpcFrameHeader(
        kind: kind,
        opcode: opcode,
        requestID: 0,
        payloadLength: UInt32(payload.count)),
      payload: payload)
  }

  /// Ends the session. The owner must call this: the reader thread keeps the
  /// client alive while the peer's end is open, so releasing the last
  /// reference does not end the session.
  public func shutdown() {
    shutdownLock.lock()
    let wasShutdown = isShutdown
    isShutdown = true
    let readLoopEnded = self.readLoopEnded
    let calledFromReader = readerThread.map { Thread.current === $0 } ?? false
    // The descriptor stays open until neither the reader nor a sender can use
    // it.
    if !wasShutdown {
      shutdownSocket()
    }
    shutdownLock.unlock()
    if !calledFromReader {
      readerDone.wait()
    } else if !readLoopEnded {
      // The read loop is still running on this thread, and `runReader()`
      // closes the descriptor when it ends.
      return
    }
    closeDescriptor()
  }

  /// SHUT_RDWR wakes the reader and any sender blocked on the socket. After
  /// the peer's shutdown() it fails and wakes no sender, and SHUT_WR wakes
  /// it.
  private func shutdownSocket() {
    Darwin.shutdown(fd, SHUT_RDWR)
    Darwin.shutdown(fd, SHUT_WR)
  }

  private func closeDescriptor() {
    sendLock.lock()
    if !closed {
      closed = true
      close(fd)
    }
    sendLock.unlock()
  }

  private static func connect(socket: Int32, path: String) throws {
    var address = sockaddr_un()
    address.sun_family = sa_family_t(AF_UNIX)
    let copied = path.withCString { pathBytes in
      withUnsafeMutableBytes(of: &address.sun_path) { destination in
        let length = strlen(pathBytes)
        guard length < destination.count, let base = destination.baseAddress
        else { return false }
        memcpy(base, pathBytes, length + 1)
        return true
      }
    }
    guard copied else { throw FSKitRpcError(errnoValue: ENAMETOOLONG) }
    let addressSize = socklen_t(MemoryLayout<sockaddr_un>.size)
    let result = withUnsafePointer(to: &address) { pointer in
      pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
        Darwin.connect(socket, $0, addressSize)
      }
    }
    guard result == 0 else { throw FSKitRpcError(errnoValue: errno) }
  }

  private func hello() throws {
    var request = EdenFSKitRpcHelloRequest()
    request.minimumVersion = UInt32(fskitRpcProtocolVersion)
    request.maximumVersion = UInt32(fskitRpcProtocolVersion)
    request.features = fskitRpcInvalidationAcksFeature | fskitRpcMutationDeadlinesFeature
    request.maximumFrameBytes = UInt32(fskitRpcMaximumFrameBytes)
    request.maximumReadBytes = UInt32(fskitRpcMaximumReadBytes)
    request.maximumWriteBytes = UInt32(fskitRpcMaximumWriteBytes)
    let response: EdenFSKitRpcHelloResponse = try call(
      .hello, request: request, response: EdenFSKitRpcHelloResponse.self)
    guard response.version == UInt32(fskitRpcProtocolVersion),
      response.maximumFrameBytes >= UInt32(fskitRpcFrameHeaderSize),
      response.maximumFrameBytes <= UInt32(fskitRpcMaximumFrameBytes),
      response.maximumReadBytes > 0,
      response.maximumReadBytes <= UInt32(fskitRpcMaximumReadBytes),
      response.maximumWriteBytes > 0,
      response.maximumWriteBytes <= UInt32(fskitRpcMaximumWriteBytes)
    else {
      throw FSKitRpcError(errnoValue: EPROTONOSUPPORT)
    }
    negotiatedFeatures = response.features
    maximumFrameBytes = response.maximumFrameBytes
    maximumReadBytes = response.maximumReadBytes
    maximumWriteBytes = response.maximumWriteBytes
  }

  private func call<Request: SwiftProtobuf.Message>(
    _ opcode: FSKitRpcOpcode,
    request: Request,
    raw: Data? = nil,
    rawDestination: UnsafeMutableRawBufferPointer? = nil,
    timeout: TimeInterval,
    lateReply: ((Int32, Data) -> Void)?
  ) throws -> (payload: Data, rawBytes: Int) {
    let payload: Data
    let startDeadline: DispatchTime?
    if var mutation = request as? any FSKitRpcMutation {
      let deadline = DispatchTime.now() + timeout
      mutation.startDeadlineUptimeNanos = deadline.uptimeNanoseconds
      payload = try mutation.serializedData()
      startDeadline = deadline
    } else {
      payload = try request.serializedData()
      startDeadline = nil
    }
    let rawCount = raw?.count ?? 0
    guard
      payload.count <= Int(maximumFrameBytes) - fskitRpcFrameHeaderSize
        - rawCount
    else {
      throw FSKitRpcError(errnoValue: E2BIG)
    }
    let entry = Pending(lateReply: lateReply)
    entry.rawDestination = rawDestination
    pendingLock.lock()
    if lost {
      pendingLock.unlock()
      throw FSKitRpcError(errnoValue: EIO)
    }
    let requestID = nextRequestID
    nextRequestID &+= 1
    if nextRequestID == 0 { nextRequestID = 1 }
    pending[requestID] = entry
    pendingLock.unlock()

    let header = FSKitRpcFrameHeader(
      kind: .request,
      opcode: opcode,
      requestID: requestID,
      payloadLength: UInt32(payload.count),
      rawLength: UInt32(rawCount))
    do {
      try send(header: header, payload: payload, raw: raw)
    } catch {
      pendingLock.lock()
      pending.removeValue(forKey: requestID)
      pendingLock.unlock()
      throw error
    }

    if entry.semaphore.wait(timeout: startDeadline ?? (.now() + timeout)) != .success {
      pendingLock.lock()
      if entry.completed {
        pendingLock.unlock()
      } else if entry.claimed {
        // The reader is copying this reply into the caller's buffer, which
        // must stay valid until it stops. A peer that stalls inside the raw
        // bytes never lets it finish, so end the session: the reader then
        // fails every pending call, this one included.
        pendingLock.unlock()
        // After shutdown() the descriptor may be closed, and the socket is
        // already shut down.
        shutdownLock.lock()
        if !isShutdown {
          shutdownSocket()
        }
        shutdownLock.unlock()
        entry.semaphore.wait()
        if entry.error != 0 {
          throw FSKitRpcError(errnoValue: ETIMEDOUT)
        }
      } else if lateReply != nil {
        entry.timedOut = true
        pendingLock.unlock()
        throw FSKitRpcError(errnoValue: ETIMEDOUT)
      } else {
        pending.removeValue(forKey: requestID)
        pendingLock.unlock()
        throw FSKitRpcError(errnoValue: ETIMEDOUT)
      }
    }
    if entry.error != 0 {
      throw FSKitRpcError(errnoValue: entry.error)
    }
    return (entry.payload, entry.rawBytesRead)
  }

  private func send(
    header: FSKitRpcFrameHeader, payload: Data, raw: Data? = nil
  ) throws {
    var frame = header.encode()
    frame.append(payload)
    sendLock.lock()
    defer { sendLock.unlock() }
    guard !closed else { throw FSKitRpcError(errnoValue: EIO) }
    do {
      try writeFully(frame)
      if let raw, !raw.isEmpty {
        try writeFully(raw)
      }
    } catch {
      // The failed write may have left part of a frame on the stream. Shut
      // the socket down before releasing `sendLock`, so that no other frame
      // follows it and the reader fails every pending call.
      shutdownSocket()
      throw error
    }
  }

  private func writeFully(_ data: Data) throws {
    try data.withUnsafeBytes { rawBuffer in
      guard let base = rawBuffer.baseAddress else { return }
      var offset = 0
      while offset < rawBuffer.count {
        let result = write(fd, base + offset, rawBuffer.count - offset)
        if result < 0 && errno == EINTR { continue }
        if result < 0 && errno == EAGAIN {
          // SO_SNDTIMEO expired before the peer read anything more.
          throw FSKitRpcError(errnoValue: ETIMEDOUT)
        }
        guard result > 0 else {
          throw FSKitRpcError(errnoValue: result < 0 ? errno : EIO)
        }
        offset += result
      }
    }
  }

  private func runReader() {
    readLoop()
    shutdownLock.lock()
    readLoopEnded = true
    let shutdownRequested = isShutdown
    shutdownLock.unlock()
    if shutdownRequested {
      closeDescriptor()
    } else {
      // The read loop ended on its own, at the end of the stream or on an
      // error. That wakes no sender, and a sender that is blocked on the
      // socket holds `sendLock`. The descriptor is still open here, because
      // shutdown() closes it only after this thread is done.
      shutdownSocket()
    }
  }

  private func readLoop() {
    guard let reader = SocketReader(fd: fd) else { return failAll() }
    while true {
      guard
        let headerBytes = reader.readExactly(
          fskitRpcFrameHeaderSize, frameStart: true),
        let header = try? FSKitRpcFrameHeader.decode(headerBytes),
        (header.kind == .response && header.requestID != 0)
          || (header.kind == .notification && header.requestID == 0),
        header.rawLength == 0
          || (header.kind == .response && header.opcode == .read),
        let payload = reader.readExactly(
          Int(header.payloadLength), frameStart: false)
      else {
        return failAll()
      }

      if header.kind == .notification {
        notificationLock.lock()
        let handler = notificationHandler
        if handler == nil {
          heldNotifications.append((header.opcode, payload))
        }
        notificationLock.unlock()
        handler?(header.opcode, payload)
        continue
      }

      // Deliver raw response bytes straight into the caller's buffer; when
      // the caller is gone, refused, or too small, drain and drop them.
      var rawBytes = 0
      var rawRefused = false
      if header.rawLength != 0 {
        pendingLock.lock()
        var destination: UnsafeMutableRawBufferPointer?
        if let entry = pending[header.requestID],
          header.error == 0,
          !entry.timedOut,
          let target = entry.rawDestination,
          Int(header.rawLength) <= target.count
        {
          entry.claimed = true
          destination = target
        }
        pendingLock.unlock()
        if let destination {
          guard
            reader.readExactly(
              into: destination, count: Int(header.rawLength))
          else {
            return failAll()
          }
          rawBytes = Int(header.rawLength)
        } else {
          rawRefused = true
          guard reader.discardExactly(Int(header.rawLength)) else {
            return failAll()
          }
        }
      }

      pendingLock.lock()
      let entry = pending.removeValue(forKey: header.requestID)
      entry?.error = header.error <= UInt32(Int32.max) ? Int32(header.error) : EIO
      if let entry, entry.error == 0, rawRefused, entry.rawDestination != nil {
        // The daemon sent more raw bytes than the caller's buffer holds.
        entry.error = EPROTO
      }
      entry?.rawBytesRead = rawBytes
      entry?.payload = payload
      entry?.completed = true
      let timedOut = entry?.timedOut ?? false
      pendingLock.unlock()
      if let entry {
        if timedOut {
          entry.lateReply?(entry.error, payload)
        } else {
          entry.semaphore.signal()
        }
      }
    }
  }

  private func failAll() {
    pendingLock.lock()
    lost = true
    let waiters = pending
    for entry in waiters.values {
      entry.error = EIO
      entry.completed = true
    }
    pending.removeAll()
    pendingLock.unlock()
    for (_, entry) in waiters {
      entry.semaphore.signal()
    }
  }
}
