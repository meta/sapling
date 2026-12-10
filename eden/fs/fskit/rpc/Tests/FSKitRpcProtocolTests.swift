/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

import Darwin
@testable import FSKitRpcProto
import Foundation
// ast-grep-ignore: swift-testing/swift/no-new-xctest
import XCTest

final class FSKitRpcProtocolTests: XCTestCase {
  private final class CompletionBox: @unchecked Sendable {
    private let lock = NSLock()
    private var replies: [UInt64: UInt64] = [:]
    private var errors: [Error] = []

    func recordReply(_ reply: UInt64, to caller: UInt64) {
      lock.lock()
      replies[caller] = reply
      lock.unlock()
    }

    func recordError(_ error: Error) {
      lock.lock()
      errors.append(error)
      lock.unlock()
    }

    func snapshot() -> ([UInt64: UInt64], [Error]) {
      lock.lock()
      defer { lock.unlock() }
      return (replies, errors)
    }
  }

  private final class NotificationBox: @unchecked Sendable {
    private let lock = NSLock()
    private var payloads: [Data] = []

    /// Returns how many payloads it holds.
    func append(_ payload: Data) -> Int {
      lock.lock()
      defer { lock.unlock() }
      payloads.append(payload)
      return payloads.count
    }

    func snapshot() -> [Data] {
      lock.lock()
      defer { lock.unlock() }
      return payloads
    }
  }

  private func fnv1a64(_ data: Data) -> UInt64 {
    data.reduce(0xcbf29ce484222325) { hash, byte in
      (hash ^ UInt64(byte)) &* 0x100000001b3
    }
  }

  private func makeAttributes(
    inode: UInt64, type: EdenFSKitRpcFileType, size: UInt64
  ) -> EdenFSKitRpcAttributes {
    var timestamp = EdenFSKitRpcTimestamp()
    timestamp.seconds = Int64(1_700_000_000 + inode % 100)
    timestamp.nanoseconds = 123_456_789
    var attributes = EdenFSKitRpcAttributes()
    attributes.inode = inode
    attributes.type = type
    attributes.mode = type == .directory ? 0o040755 : 0o100644
    attributes.linkCount = type == .directory ? 2 : 1
    attributes.uid = 501
    attributes.gid = 20
    attributes.size = size
    attributes.allocatedBytes = 4096
    attributes.accessTime = timestamp
    attributes.modificationTime = timestamp
    attributes.changeTime = timestamp
    return attributes
  }

  func testFrameHeaderHasStableLittleEndianEncoding() throws {
    let header = FSKitRpcFrameHeader(
      kind: .response,
      opcode: .readDirectory,
      requestID: 0x0102030405060708,
      payloadLength: 0x00123456,
      rawLength: 0x000A0B0C,
      error: 5)
    let expected = Data([
      0x45, 0x52, 0x50, 0x43, 0x01, 0x00, 0x02, 0x00,
      0x0e, 0x00, 0x00, 0x00, 0x08, 0x07, 0x06, 0x05,
      0x04, 0x03, 0x02, 0x01, 0x56, 0x34, 0x12, 0x00,
      0x0c, 0x0b, 0x0a, 0x00, 0x05, 0x00, 0x00, 0x00,
    ])

    XCTAssertEqual(header.encode(), expected)
    XCTAssertEqual(try FSKitRpcFrameHeader.decode(expected), header)
  }

  func testDecodesHeaderFromSliceWithNonzeroStartIndex() throws {
    let first = FSKitRpcFrameHeader(kind: .request, opcode: .ping, requestID: 1)
    let second = FSKitRpcFrameHeader(
      kind: .response, opcode: .readDirectory, requestID: 2, error: 5)
    let buffer = first.encode() + second.encode()
    let slice = buffer[fskitRpcFrameHeaderSize...]

    XCTAssertEqual(slice.startIndex, fskitRpcFrameHeaderSize)
    XCTAssertEqual(try FSKitRpcFrameHeader.decode(slice), second)
  }

  func testRejectsUnsupportedFlags() {
    let header = FSKitRpcFrameHeader(kind: .request, opcode: .read, flags: 1)

    XCTAssertThrowsError(try FSKitRpcFrameHeader.decode(header.encode())) { error in
      XCTAssertEqual(error as? FSKitRpcFrameDecodeError, .unsupportedFlags)
    }
  }

  func testRejectsPayloadOverFrameLimit() {
    let header = FSKitRpcFrameHeader(
      kind: .request,
      opcode: .read,
      payloadLength: UInt32(fskitRpcMaximumFrameBytes - fskitRpcFrameHeaderSize + 1))

    XCTAssertThrowsError(try FSKitRpcFrameHeader.decode(header.encode())) { error in
      XCTAssertEqual(error as? FSKitRpcFrameDecodeError, .payloadTooLarge)
    }
  }

  func testRejectsPayloadPlusRawOverFrameLimit() {
    let header = FSKitRpcFrameHeader(
      kind: .response,
      opcode: .read,
      payloadLength: UInt32(fskitRpcMaximumFrameBytes - fskitRpcFrameHeaderSize),
      rawLength: 1)

    XCTAssertThrowsError(try FSKitRpcFrameHeader.decode(header.encode())) { error in
      XCTAssertEqual(error as? FSKitRpcFrameDecodeError, .payloadTooLarge)
    }
  }

  func testRejectsMalformedHeaderFields() {
    let valid = FSKitRpcFrameHeader(kind: .request, opcode: .ping).encode()

    func assertDecodeError(
      _ data: Data, _ expected: FSKitRpcFrameDecodeError
    ) {
      XCTAssertThrowsError(try FSKitRpcFrameHeader.decode(data)) { error in
        XCTAssertEqual(error as? FSKitRpcFrameDecodeError, expected)
      }
    }

    assertDecodeError(
      Data(count: fskitRpcFrameHeaderSize - 1), .invalidHeaderLength)
    assertDecodeError(
      Data(count: fskitRpcFrameHeaderSize + 1), .invalidHeaderLength)

    var badMagic = valid
    badMagic[0] ^= 0xff
    assertDecodeError(badMagic, .invalidMagic)

    var badVersion = valid
    badVersion[4] = 2
    assertDecodeError(badVersion, .unsupportedVersion)

    for kind: UInt8 in [0, 5] {
      var badKind = valid
      badKind[6] = kind
      assertDecodeError(badKind, .invalidKind)
    }

    var badReserved = valid
    badReserved[7] = 1
    assertDecodeError(badReserved, .invalidReserved)

    var badOpcode = valid
    badOpcode[8] = 0xff
    badOpcode[9] = 0xff
    assertDecodeError(badOpcode, .invalidOpcode)

    let maxPayload = FSKitRpcFrameHeader(
      kind: .request,
      opcode: .read,
      payloadLength: UInt32.max
    ).encode()
    assertDecodeError(maxPayload, .payloadTooLarge)

    let overflowRaw = FSKitRpcFrameHeader(
      kind: .response,
      opcode: .read,
      payloadLength: 1,
      rawLength: UInt32.max
    ).encode()
    assertDecodeError(overflowRaw, .payloadTooLarge)
  }

  func testHelloRequestMatchesCrossLanguageGoldenBytes() throws {
    var hello = EdenFSKitRpcHelloRequest()
    hello.minimumVersion = 1
    hello.maximumVersion = 1
    hello.features = fskitRpcInvalidationAcksFeature | fskitRpcMutationDeadlinesFeature
    hello.maximumFrameBytes = UInt32(fskitRpcMaximumFrameBytes)
    hello.maximumReadBytes = UInt32(fskitRpcMaximumReadBytes)
    hello.maximumWriteBytes = UInt32(fskitRpcMaximumWriteBytes)
    let expected = Data([
      0x08, 0x01, 0x10, 0x01, 0x18, 0x05, 0x20, 0x80, 0x80, 0x80, 0x02,
      0x28, 0x80, 0x80, 0x40, 0x30, 0x80, 0x80, 0x40,
    ])

    XCTAssertEqual(try hello.serializedData(), expected)
  }

  func testPreservesUnknownOptionalFields() throws {
    let encoded = Data([0x08, 0x01, 0xa0, 0x06, 0x07])

    let hello = try EdenFSKitRpcHelloRequest(serializedData: encoded)

    XCTAssertEqual(hello.minimumVersion, 1)
    XCTAssertEqual(try hello.serializedData(), encoded)
  }

  func testRepresentativePayloadsMatchGoldenHashes() throws {
    var lookup = EdenFSKitRpcLookupResponse()
    lookup.attributes = makeAttributes(inode: 42, type: .regular, size: 420)
    lookup.referenceCount = 1

    var readdir = EdenFSKitRpcReadDirectoryResponse()
    for index in 0..<256 {
      var entry = EdenFSKitRpcDirectoryEntry()
      entry.inode = UInt64(1000 + index)
      entry.name = Data(String(format: "entry-%03d", index).utf8)
      entry.cookie = UInt64(index + 1)
      entry.type = .regular
      entry.attributes = makeAttributes(
        inode: entry.inode, type: .regular, size: UInt64(index * 17 + 1))
      readdir.entries.append(entry)
    }
    readdir.verifier = 0x1122334455667788
    readdir.eof = true

    var rename = EdenFSKitRpcRenameResponse()
    rename.movedAttributes = makeAttributes(inode: 42, type: .regular, size: 420)
    rename.sourceParentAttributes = makeAttributes(
      inode: 2, type: .directory, size: 4096)
    rename.destinationParentAttributes = makeAttributes(
      inode: 3, type: .directory, size: 4096)
    rename.overwrittenAttributes = makeAttributes(
      inode: 84, type: .regular, size: 840)

    // Read data rides as raw frame bytes, so the Protobuf response carries
    // only the post-operation attributes.
    var read = EdenFSKitRpcReadResponse()
    read.attributes = makeAttributes(inode: 42, type: .regular, size: 420)

    let lookupBytes = try lookup.serializedData()
    let readdirBytes = try readdir.serializedData()
    let renameBytes = try rename.serializedData()
    let readBytes = try read.serializedData()
    XCTAssertEqual(lookupBytes.count, 64)
    XCTAssertEqual(fnv1a64(lookupBytes), 0x0fed25c9042872f2)
    XCTAssertEqual(readdirBytes.count, 21_381)
    XCTAssertEqual(fnv1a64(readdirBytes), 0x197982bb40b4299b)
    XCTAssertEqual(renameBytes.count, 248)
    XCTAssertEqual(fnv1a64(renameBytes), 0x3c539574328bd3a2)
    XCTAssertEqual(readBytes.count, 62)
    XCTAssertEqual(fnv1a64(readBytes), 0x533f936ce675f535)
  }

  func testClientMatchesOutOfOrderRepliesByRequestID() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let completion = CompletionBox()
    let callers = DispatchGroup()
    for inode in [41, 42] as [UInt64] {
      callers.enter()
      DispatchQueue.global().async {
        defer { callers.leave() }
        do {
          var request = EdenFSKitRpcGetAttributesRequest()
          request.inode = inode
          let reply: EdenFSKitRpcGetAttributesResponse = try client.call(
            .getAttributes,
            request: request,
            response: EdenFSKitRpcGetAttributesResponse.self,
            timeout: 2)
          completion.recordReply(reply.attributes.inode, to: inode)
        } catch {
          completion.recordError(error)
        }
      }
    }

    let first = try readFrame(sockets.server)
    let second = try readFrame(sockets.server)
    for frame in [second, first] {
      let request = try EdenFSKitRpcGetAttributesRequest(
        serializedData: frame.payload)
      var response = EdenFSKitRpcGetAttributesResponse()
      response.attributes.inode = request.inode
      try writeResponse(
        sockets.server, request: frame.header,
        payload: response.serializedData())
    }
    XCTAssertEqual(callers.wait(timeout: .now() + 2), .success)
    let result = completion.snapshot()
    XCTAssertEqual(result.0, [41: 41, 42: 42])
    XCTAssertTrue(result.1.isEmpty)
  }

  func testTimedOutRenameCarriesItsDeadline() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }

    let before = DispatchTime.now()
    XCTAssertThrowsError(
      try client.call(
        .rename, request: EdenFSKitRpcRenameRequest(),
        response: EdenFSKitRpcRenameResponse.self, timeout: 0.01)
    ) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, ETIMEDOUT)
    }
    let frame = try readFrame(sockets.server)
    let rename = try EdenFSKitRpcRenameRequest(serializedData: frame.payload)
    XCTAssertGreaterThanOrEqual(rename.startDeadlineUptimeNanos, (before + 0.01).uptimeNanoseconds)
    XCTAssertLessThanOrEqual(rename.startDeadlineUptimeNanos, DispatchTime.now().uptimeNanoseconds)
  }

  func testClientTimesOutAndRejectsOversizedPayloads() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }

    XCTAssertThrowsError(
      try client.call(
        .ping, request: EdenFSKitRpcPingRequest(),
        response: EdenFSKitRpcPingResponse.self, timeout: 0.01)
        as EdenFSKitRpcPingResponse
    ) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, ETIMEDOUT)
    }

    XCTAssertThrowsError(
      try client.call(
        .write, request: EdenFSKitRpcWriteRequest(),
        raw: Data(repeating: 0, count: fskitRpcMaximumFrameBytes),
        response: EdenFSKitRpcWriteResponse.self)
        as EdenFSKitRpcWriteResponse
    ) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, E2BIG)
    }
  }

  func testClientReadsReplyWrittenOneByteAtATime() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let completion = CompletionBox()
    let caller = startGetAttributes(client, inode: 41, completion: completion)

    let request = try readFrame(sockets.server)
    var response = EdenFSKitRpcGetAttributesResponse()
    response.attributes = makeAttributes(inode: 41, type: .regular, size: 410)
    let payload = try response.serializedData()
    for byte in replyFrame(to: request.header, payload: payload) {
      try writeAll(sockets.server, data: Data([byte]))
    }

    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertEqual(result.0, [41: fnv1a64(payload)])
    XCTAssertTrue(result.1.isEmpty)
  }

  func testClientReadsTwoRepliesFromOneWrite() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let completion = CompletionBox()
    let callers = ([41, 42] as [UInt64]).map {
      startGetAttributes(client, inode: $0, completion: completion)
    }

    var frames = Data()
    var expected: [UInt64: UInt64] = [:]
    for _ in callers {
      let frame = try readFrame(sockets.server)
      let request = try EdenFSKitRpcGetAttributesRequest(
        serializedData: frame.payload)
      var response = EdenFSKitRpcGetAttributesResponse()
      response.attributes = makeAttributes(
        inode: request.inode, type: .regular, size: request.inode * 10)
      let payload = try response.serializedData()
      frames += replyFrame(to: frame.header, payload: payload)
      expected[request.inode] = fnv1a64(payload)
    }
    try writeAll(sockets.server, data: frames)

    for caller in callers {
      XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    }
    let result = completion.snapshot()
    XCTAssertEqual(expected.count, 2)
    XCTAssertEqual(result.0, expected)
    XCTAssertTrue(result.1.isEmpty)
  }

  func testClientReadsRawDataThatArrivesInPieces() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let raw = Data((0..<200_000).map { UInt8($0 % 251) })
    let completion = CompletionBox()
    let received = ReadReplyBox()
    let caller = DispatchGroup()
    caller.enter()
    DispatchQueue.global().async {
      defer { caller.leave() }
      var bytes = [UInt8](repeating: 0, count: raw.count)
      do {
        let reply = try bytes.withUnsafeMutableBytes { destination in
          try client.callWithRawResponse(
            .read, request: EdenFSKitRpcReadRequest(),
            response: EdenFSKitRpcReadResponse.self, into: destination,
            timeout: 10)
        }
        received.set(reply.response, raw: Array(bytes[..<reply.rawBytes]))
      } catch {
        completion.recordError(error)
      }
    }

    let request = try readFrame(sockets.server)
    var response = EdenFSKitRpcReadResponse()
    response.attributes = makeAttributes(inode: 42, type: .regular, size: 420)
    let frame = replyFrame(
      to: request.header, payload: try response.serializedData(), raw: raw)
    // The first piece ends inside the header. The second one has the rest of
    // the header, the payload and the first raw bytes.
    var offset = 0
    for count in [10, 3_000, 1, 20_000, 70_000, frame.count] {
      let end = min(offset + count, frame.count)
      try writeAll(sockets.server, data: frame.subdata(in: offset..<end))
      offset = end
      usleep(20_000)
    }

    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    XCTAssertTrue(completion.snapshot().1.isEmpty)
    let reply = try XCTUnwrap(received.get())
    XCTAssertEqual(reply.response, response)
    XCTAssertEqual(reply.raw.count, raw.count)
    XCTAssertTrue(reply.raw.elementsEqual(raw))
  }

  func testClientDropsRefusedRawDataThatIsPartlyBuffered() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let completion = CompletionBox()
    let readCaller = DispatchGroup()
    readCaller.enter()
    DispatchQueue.global().async {
      defer { readCaller.leave() }
      // Smaller than the raw bytes of the reply, so the client drops them.
      var bytes = [UInt8](repeating: 0, count: 16)
      do {
        _ = try bytes.withUnsafeMutableBytes { destination in
          try client.callWithRawResponse(
            .read, request: EdenFSKitRpcReadRequest(),
            response: EdenFSKitRpcReadResponse.self, into: destination,
            timeout: 10)
        }
        completion.recordReply(0, to: 0)
      } catch {
        completion.recordError(error)
      }
    }
    let readRequest = try readFrame(sockets.server)
    let caller = startGetAttributes(client, inode: 42, completion: completion)
    let attributesRequest = try readFrame(sockets.server)

    let refused = replyFrame(
      to: readRequest.header, payload: Data(),
      raw: Data(repeating: 0x5a, count: 40_000))
    var response = EdenFSKitRpcGetAttributesResponse()
    response.attributes = makeAttributes(inode: 42, type: .regular, size: 420)
    let payload = try response.serializedData()
    // The first write has the header and 1000 of the raw bytes. The second
    // one has the other raw bytes and, behind them, the next reply.
    let split = fskitRpcFrameHeaderSize + 1_000
    try writeAll(sockets.server, data: refused.subdata(in: 0..<split))
    usleep(20_000)
    try writeAll(
      sockets.server,
      data: refused.subdata(in: split..<refused.count)
        + replyFrame(to: attributesRequest.header, payload: payload))

    XCTAssertEqual(readCaller.wait(timeout: .now() + 5), .success)
    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertEqual(result.0, [42: fnv1a64(payload)])
    XCTAssertEqual(
      result.1.map { ($0 as? FSKitRpcError)?.errnoValue }, [EPROTO])
  }

  func testShutdownReturnsWhileTheReaderWaitsForAReply() throws {
    for _ in 0..<100 {
      let sockets = try makeSocketPair()
      defer { close(sockets.server) }
      let client = try FSKitRpcClient(
        fileDescriptor: sockets.client, performHello: false)
      let completion = CompletionBox()
      let caller = startGetAttributes(client, inode: 41, completion: completion)
      let request = try readFrame(sockets.server)
      try writeResponse(
        sockets.server, request: request.header, payload: Data())
      XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)

      let finished = DispatchGroup()
      finished.enter()
      DispatchQueue.global().async {
        client.shutdown()
        finished.leave()
      }
      guard finished.wait(timeout: .now() + 5) == .success else {
        return XCTFail("shutdown() did not return")
      }
      XCTAssertThrowsError(try client.ping(timeout: 1)) { error in
        XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, EIO)
      }
    }
  }

  func testSecondShutdownWaitsForTheReader() throws {
    let sockets = try makeSocketPair()
    defer { close(sockets.server) }
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    // ast-grep-ignore: common/swift/discourage-dispatch-semaphore
    let inCallback = DispatchSemaphore(value: 0)
    // ast-grep-ignore: common/swift/discourage-dispatch-semaphore
    let release = DispatchSemaphore(value: 0)

    // The late reply runs on the reader thread. It shuts the client down and
    // then keeps the reader busy.
    XCTAssertThrowsError(
      try client.call(
        .ping, request: EdenFSKitRpcPingRequest(),
        response: EdenFSKitRpcPingResponse.self, timeout: 0.01,
        lateReply: { _, _ in
          client.shutdown()
          inCallback.signal()
          release.wait()
        })
        as EdenFSKitRpcPingResponse
    ) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, ETIMEDOUT)
    }
    let request = try readFrame(sockets.server)
    try writeResponse(sockets.server, request: request.header, payload: Data())
    XCTAssertEqual(inCallback.wait(timeout: .now() + 5), .success)

    let finished = DispatchGroup()
    finished.enter()
    DispatchQueue.global().async {
      client.shutdown()
      finished.leave()
    }
    XCTAssertEqual(finished.wait(timeout: .now() + 0.2), .timedOut)
    release.signal()
    XCTAssertEqual(finished.wait(timeout: .now() + 5), .success)
  }

  func testPeerShutdownReleasesABlockedSender() throws {
    let sockets = try makeSocketPair()
    defer { close(sockets.server) }
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer { client.shutdown() }
    let completion = CompletionBox()
    let caller = startCallThatBlocksInWrite(client, completion: completion)
    XCTAssertTrue(waitUntilWriterSleeps(sockets.server))
    // On macOS this does not wake the sender. The client's reader sees the
    // end of the stream and has to.
    XCTAssertEqual(Darwin.shutdown(sockets.server, SHUT_RDWR), 0)

    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertTrue(result.0.isEmpty)
    XCTAssertEqual(result.1.count, 1)
  }

  func testShutdownReleasesASenderBlockedAfterThePeerShutDown() throws {
    let sockets = try makeSocketPair()
    defer { close(sockets.server) }
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    let completion = CompletionBox()
    let caller = startCallThatBlocksInWrite(client, completion: completion)
    XCTAssertTrue(waitUntilWriterSleeps(sockets.server))
    // On macOS this does not wake the sender, and from here on a
    // shutdown(SHUT_RDWR) of the client's socket fails with ENOTCONN.
    XCTAssertEqual(Darwin.shutdown(sockets.server, SHUT_RDWR), 0)

    let finished = DispatchGroup()
    finished.enter()
    DispatchQueue.global().async {
      client.shutdown()
      finished.leave()
    }
    guard finished.wait(timeout: .now() + 5) == .success else {
      return XCTFail("shutdown() did not return")
    }
    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertTrue(result.0.isEmpty)
    XCTAssertEqual(result.1.count, 1)
  }

  func testClientHoldsNotificationsUntilAHandlerIsSet() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    func notification(_ tag: UInt8) -> Data {
      FSKitRpcFrameHeader(
        kind: .notification, opcode: .invalidationBatch, payloadLength: 1
      ).encode() + Data([tag])
    }
    // The reply is behind both notifications on the stream, so the reader has
    // taken them once the caller has its reply.
    let completion = CompletionBox()
    let caller = startGetAttributes(client, inode: 41, completion: completion)
    let request = try readFrame(sockets.server)
    try writeAll(
      sockets.server,
      data: notification(1) + notification(2)
        + replyFrame(to: request.header, payload: Data()))
    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)

    let received = NotificationBox()
    let third = XCTestExpectation(description: "notification after the handler")
    client.onNotification = { _, payload in
      if received.append(payload) == 3 { third.fulfill() }
    }
    XCTAssertEqual(received.snapshot(), [Data([1]), Data([2])])

    try writeAll(sockets.server, data: notification(3))
    wait(for: [third], timeout: 5)
    XCTAssertEqual(received.snapshot(), [Data([1]), Data([2]), Data([3])])
  }

  func testHandlerOfAHeldNotificationMayShutTheClientDown() throws {
    let sockets = try makeSocketPair()
    defer { close(sockets.server) }
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    func notification(_ tag: UInt8) -> Data {
      FSKitRpcFrameHeader(
        kind: .notification, opcode: .invalidationBatch, payloadLength: 1
      ).encode() + Data([tag])
    }
    // The reply is behind the notification on the stream, so the reader has
    // taken it once the caller has its reply.
    let completion = CompletionBox()
    let caller = startGetAttributes(client, inode: 41, completion: completion)
    let request = try readFrame(sockets.server)
    try writeAll(
      sockets.server,
      data: notification(1) + replyFrame(to: request.header, payload: Data()))
    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)

    let finished = DispatchGroup()
    finished.enter()
    DispatchQueue.global().async {
      client.onNotification = { _, payload in
        guard payload == Data([1]) else { return }
        // shutdown() waits for the reader. The pause lets the reader take the
        // second notification first, which it must not wait to hand over.
        try? self.writeAll(sockets.server, data: notification(2))
        Thread.sleep(forTimeInterval: 0.05)
        client.shutdown()
      }
      finished.leave()
    }
    guard finished.wait(timeout: .now() + 5) == .success else {
      return XCTFail("setting onNotification did not return")
    }
  }

  func testClientFailsCallsWhenPeerDisconnects() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer { client.shutdown() }
    let completion = CompletionBox()
    let caller = DispatchGroup()
    caller.enter()
    DispatchQueue.global().async {
      defer { caller.leave() }
      do {
        let _: EdenFSKitRpcPingResponse = try client.call(
          .ping,
          request: EdenFSKitRpcPingRequest(),
          response: EdenFSKitRpcPingResponse.self,
          timeout: 10)
        completion.recordReply(0, to: 1)
      } catch {
        completion.recordError(error)
      }
    }

    _ = try readFrame(sockets.server)
    close(sockets.server)

    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertTrue(result.0.isEmpty)
    XCTAssertEqual(
      result.1.map { ($0 as? FSKitRpcError)?.errnoValue }, [EIO])
    XCTAssertThrowsError(try client.ping(timeout: 1)) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, EIO)
    }
  }

  func testSendTimeoutEndsTheSession() throws {
    let sockets = try makeSocketPair()
    defer { close(sockets.server) }
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false, sendTimeout: 0.2)
    defer { client.shutdown() }
    let waiting = CompletionBox()
    let waiter = startGetAttributes(client, inode: 41, completion: waiting)
    _ = try readFrame(sockets.server)
    // From here on nothing reads the server end.
    let blocked = CompletionBox()
    let sender = startCallThatBlocksInWrite(client, completion: blocked)

    XCTAssertEqual(sender.wait(timeout: .now() + 5), .success)
    XCTAssertEqual(
      blocked.snapshot().1.map { ($0 as? FSKitRpcError)?.errnoValue },
      [ETIMEDOUT])
    XCTAssertEqual(waiter.wait(timeout: .now() + 5), .success)
    XCTAssertEqual(
      waiting.snapshot().1.map { ($0 as? FSKitRpcError)?.errnoValue }, [EIO])
    XCTAssertThrowsError(try client.ping(timeout: 1)) { error in
      XCTAssertEqual((error as? FSKitRpcError)?.errnoValue, EIO)
    }
  }

  func testReadTimesOutWhenThePeerStallsInsideTheRawData() throws {
    let sockets = try makeSocketPair()
    let client = try FSKitRpcClient(
      fileDescriptor: sockets.client, performHello: false)
    defer {
      client.shutdown()
      close(sockets.server)
    }
    let completion = CompletionBox()
    let caller = DispatchGroup()
    caller.enter()
    DispatchQueue.global().async {
      defer { caller.leave() }
      var bytes = [UInt8](repeating: 0, count: 4_096)
      do {
        _ = try bytes.withUnsafeMutableBytes { destination in
          try client.callWithRawResponse(
            .read, request: EdenFSKitRpcReadRequest(),
            response: EdenFSKitRpcReadResponse.self, into: destination,
            timeout: 0.2)
        }
        completion.recordReply(0, to: 0)
      } catch {
        completion.recordError(error)
      }
    }

    let request = try readFrame(sockets.server)
    let reply = replyFrame(
      to: request.header, payload: Data(),
      raw: Data(repeating: 0x5a, count: 4_096))
    // The header and 1000 of the raw bytes, and then nothing. The server end
    // stays open.
    try writeAll(
      sockets.server,
      data: reply.subdata(in: 0..<fskitRpcFrameHeaderSize + 1_000))

    XCTAssertEqual(caller.wait(timeout: .now() + 5), .success)
    let result = completion.snapshot()
    XCTAssertTrue(result.0.isEmpty)
    XCTAssertEqual(
      result.1.map { ($0 as? FSKitRpcError)?.errnoValue }, [ETIMEDOUT])
  }

  private func makeSocketPair() throws -> (client: Int32, server: Int32) {
    var descriptors = [Int32](repeating: -1, count: 2)
    guard socketpair(AF_UNIX, SOCK_STREAM, 0, &descriptors) == 0 else {
      throw FSKitRpcError(errnoValue: errno)
    }
    return (descriptors[0], descriptors[1])
  }

  private func readFrame(
    _ fileDescriptor: Int32
  ) throws -> (header: FSKitRpcFrameHeader, payload: Data) {
    let headerData = try readExactly(fileDescriptor, count: fskitRpcFrameHeaderSize)
    let header = try FSKitRpcFrameHeader.decode(headerData)
    return (
      header,
      try readExactly(fileDescriptor, count: Int(header.payloadLength))
    )
  }

  private func writeResponse(
    _ fileDescriptor: Int32, request: FSKitRpcFrameHeader, payload: Data
  ) throws {
    try writeAll(
      fileDescriptor,
      data: FSKitRpcFrameHeader(
        kind: .response,
        opcode: request.opcode,
        requestID: request.requestID,
        payloadLength: UInt32(payload.count)
      ).encode() + payload)
  }

  private func readExactly(_ fileDescriptor: Int32, count: Int) throws -> Data {
    var bytes = [UInt8](repeating: 0, count: count)
    try bytes.withUnsafeMutableBytes { buffer in
      var offset = 0
      while offset < count {
        let result = read(
          fileDescriptor, buffer.baseAddress! + offset, count - offset)
        guard result > 0 else { throw FSKitRpcError(errnoValue: EIO) }
        offset += result
      }
    }
    return Data(bytes)
  }

  private func writeAll(_ fileDescriptor: Int32, data: Data) throws {
    try data.withUnsafeBytes { bytes in
      var offset = 0
      while offset < bytes.count {
        let result = write(
          fileDescriptor, bytes.baseAddress! + offset, bytes.count - offset)
        guard result > 0 else { throw FSKitRpcError(errnoValue: EIO) }
        offset += result
      }
    }
  }

  /// Whether the bytes waiting at `fileDescriptor` stopped growing within 10
  /// seconds. From then on the socket is full and its writer sleeps in
  /// write().
  private func waitUntilWriterSleeps(_ fileDescriptor: Int32) -> Bool {
    var previous: Int32 = 0
    for _ in 0..<500 {
      usleep(20_000)
      var waiting: Int32 = 0
      var size = socklen_t(MemoryLayout<Int32>.size)
      guard
        getsockopt(fileDescriptor, SOL_SOCKET, SO_NREAD, &waiting, &size) == 0
      else {
        return false
      }
      if waiting != 0 && waiting == previous {
        return true
      }
      previous = waiting
    }
    return false
  }

  /// Issues a Lookup on another queue whose request is twice the socket
  /// buffer. Nothing reads the server end, so the call blocks in write().
  private func startCallThatBlocksInWrite(
    _ client: FSKitRpcClient, completion: CompletionBox
  ) -> DispatchGroup {
    let caller = DispatchGroup()
    caller.enter()
    DispatchQueue.global().async {
      defer { caller.leave() }
      do {
        var request = EdenFSKitRpcLookupRequest()
        request.name = Data(count: 2 << 20)
        let _: EdenFSKitRpcLookupResponse = try client.call(
          .lookup, request: request,
          response: EdenFSKitRpcLookupResponse.self, timeout: 10)
        completion.recordReply(0, to: 1)
      } catch {
        completion.recordError(error)
      }
    }
    return caller
  }

  private final class ReadReplyBox: @unchecked Sendable {
    private let lock = NSLock()
    private var reply: (response: EdenFSKitRpcReadResponse, raw: [UInt8])?

    func set(_ response: EdenFSKitRpcReadResponse, raw: [UInt8]) {
      lock.lock()
      reply = (response, raw)
      lock.unlock()
    }

    func get() -> (response: EdenFSKitRpcReadResponse, raw: [UInt8])? {
      lock.lock()
      defer { lock.unlock() }
      return reply
    }
  }

  /// Issues GetAttributes for `inode` on another queue and records the hash of
  /// the reply's payload under `inode`.
  private func startGetAttributes(
    _ client: FSKitRpcClient, inode: UInt64, completion: CompletionBox
  ) -> DispatchGroup {
    let caller = DispatchGroup()
    caller.enter()
    DispatchQueue.global().async {
      defer { caller.leave() }
      do {
        var request = EdenFSKitRpcGetAttributesRequest()
        request.inode = inode
        let reply: EdenFSKitRpcGetAttributesResponse = try client.call(
          .getAttributes,
          request: request,
          response: EdenFSKitRpcGetAttributesResponse.self,
          timeout: 10)
        completion.recordReply(
          self.fnv1a64(try reply.serializedData()), to: inode)
      } catch {
        completion.recordError(error)
      }
    }
    return caller
  }

  private func replyFrame(
    to request: FSKitRpcFrameHeader, payload: Data, raw: Data = Data()
  ) -> Data {
    FSKitRpcFrameHeader(
      kind: .response,
      opcode: request.opcode,
      requestID: request.requestID,
      payloadLength: UInt32(payload.count),
      rawLength: UInt32(raw.count)
    ).encode() + payload + raw
  }
}
