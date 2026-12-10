/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

import Foundation

let fskitRpcFrameMagic: UInt32 = 0x43505245
let fskitRpcProtocolVersion: UInt16 = 1
public let fskitRpcFrameHeaderSize = 32
let fskitRpcMaximumFrameBytes = 4 << 20
let fskitRpcMaximumReadBytes = 1 << 20
let fskitRpcMaximumWriteBytes = 1 << 20

let fskitRpcKnownFlags: UInt16 = 0

let fskitRpcInvalidationAcksFeature: UInt64 = 1 << 0
let fskitRpcMutationDeadlinesFeature: UInt64 = 1 << 2

enum FSKitRpcFrameKind: UInt8 {
  case request = 1
  case response = 2
  case notification = 3
  case acknowledgement = 4
}

public enum FSKitRpcOpcode: UInt16 {
  case hello = 1
  case ping = 2
  case getAttributes = 10
  case setAttributes = 11
  case lookup = 12
  case verifyRoot = 13
  case readDirectory = 14
  case readLink = 20
  case read = 21
  case write = 22
  case fsync = 23
  case create = 30
  case mkdir = 31
  case symlink = 32
  case makeSocket = 33
  case remove = 40
  case rmdir = 41
  case rename = 42
  case reclaim = 50
  case invalidationBatch = 60
  case invalidationAck = 61
}

struct FSKitRpcFrameHeader: Equatable {
  var kind: FSKitRpcFrameKind
  var opcode: FSKitRpcOpcode
  var flags: UInt16 = 0
  var requestID: UInt64 = 0
  /// Length of the Protobuf message that follows the header.
  var payloadLength: UInt32 = 0
  /// Length of the raw bulk bytes after the Protobuf payload. Version 1
  /// permits raw bytes only on Read responses and Write requests. `decode(_:)`
  /// checks the 4 MiB frame cap and leaves the per-opcode rule to the session.
  var rawLength: UInt32 = 0
  var error: UInt32 = 0

  func encode() -> Data {
    var data = Data(capacity: fskitRpcFrameHeaderSize)
    data.appendLittleEndian(fskitRpcFrameMagic)
    data.appendLittleEndian(fskitRpcProtocolVersion)
    data.append(kind.rawValue)
    data.append(0)
    data.appendLittleEndian(opcode.rawValue)
    data.appendLittleEndian(flags)
    data.appendLittleEndian(requestID)
    data.appendLittleEndian(payloadLength)
    data.appendLittleEndian(rawLength)
    data.appendLittleEndian(error)
    return data
  }

  static func decode(_ data: Data) throws -> Self {
    guard data.count == fskitRpcFrameHeaderSize else {
      throw FSKitRpcFrameDecodeError.invalidHeaderLength
    }
    var offset = 0
    guard try data.readLittleEndian(at: &offset, as: UInt32.self) == fskitRpcFrameMagic else {
      throw FSKitRpcFrameDecodeError.invalidMagic
    }
    guard try data.readLittleEndian(at: &offset, as: UInt16.self) == fskitRpcProtocolVersion else {
      throw FSKitRpcFrameDecodeError.unsupportedVersion
    }
    guard let kind = FSKitRpcFrameKind(rawValue: data[data.startIndex + offset]) else {
      throw FSKitRpcFrameDecodeError.invalidKind
    }
    offset += 1
    guard data[data.startIndex + offset] == 0 else {
      throw FSKitRpcFrameDecodeError.invalidReserved
    }
    offset += 1
    let opcodeValue = try data.readLittleEndian(at: &offset, as: UInt16.self)
    guard let opcode = FSKitRpcOpcode(rawValue: opcodeValue) else {
      throw FSKitRpcFrameDecodeError.invalidOpcode
    }
    let flags = try data.readLittleEndian(at: &offset, as: UInt16.self)
    guard flags & ~fskitRpcKnownFlags == 0 else {
      throw FSKitRpcFrameDecodeError.unsupportedFlags
    }
    let requestID = try data.readLittleEndian(at: &offset, as: UInt64.self)
    let payloadLength = try data.readLittleEndian(at: &offset, as: UInt32.self)
    let rawLength = try data.readLittleEndian(at: &offset, as: UInt32.self)
    guard payloadLength <= UInt32(fskitRpcMaximumFrameBytes - fskitRpcFrameHeaderSize),
      rawLength <= UInt32(fskitRpcMaximumFrameBytes - fskitRpcFrameHeaderSize) - payloadLength
    else {
      throw FSKitRpcFrameDecodeError.payloadTooLarge
    }
    let error = try data.readLittleEndian(at: &offset, as: UInt32.self)
    return Self(
      kind: kind,
      opcode: opcode,
      flags: flags,
      requestID: requestID,
      payloadLength: payloadLength,
      rawLength: rawLength,
      error: error)
  }
}

enum FSKitRpcFrameDecodeError: Error, Equatable {
  case invalidHeaderLength
  case invalidMagic
  case unsupportedVersion
  case invalidKind
  case invalidReserved
  case invalidOpcode
  case unsupportedFlags
  case payloadTooLarge
}

private extension Data {
  mutating func appendLittleEndian<T: FixedWidthInteger>(_ value: T) {
    var littleEndian = value.littleEndian
    Swift.withUnsafeBytes(of: &littleEndian) { append(contentsOf: $0) }
  }

  func readLittleEndian<T: FixedWidthInteger>(
    at offset: inout Int, as: T.Type
  ) throws -> T {
    guard count - offset >= MemoryLayout<T>.size else {
      throw FSKitRpcFrameDecodeError.invalidHeaderLength
    }
    let value = withUnsafeBytes {
      $0.loadUnaligned(fromByteOffset: offset, as: T.self)
    }
    offset += MemoryLayout<T>.size
    return T(littleEndian: value)
  }
}
