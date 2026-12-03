/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

@testable import FSKitRpcProto
import Foundation
// ast-grep-ignore: swift-testing/swift/no-new-xctest
import XCTest

final class FSKitRpcProtocolTests: XCTestCase {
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
    hello.features = fskitRpcInvalidationAcksFeature | fskitRpcTakeoverFeature
    hello.maximumFrameBytes = UInt32(fskitRpcMaximumFrameBytes)
    hello.maximumReadBytes = UInt32(fskitRpcMaximumReadBytes)
    hello.maximumWriteBytes = UInt32(fskitRpcMaximumWriteBytes)
    let expected = Data([
      0x08, 0x01, 0x10, 0x01, 0x18, 0x03, 0x20, 0x80, 0x80, 0x80, 0x02,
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
}
