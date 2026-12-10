/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <span>

namespace facebook::eden::fskit::rpc {

inline constexpr uint32_t kFrameMagic = 0x43505245;
inline constexpr uint16_t kProtocolVersion = 1;
inline constexpr size_t kFrameHeaderSize = 32;
inline constexpr uint32_t kMaximumFrameBytes = 4 << 20;
inline constexpr uint32_t kMaximumReadBytes = 1 << 20;
inline constexpr uint32_t kMaximumWriteBytes = 1 << 20;

inline constexpr uint16_t kKnownFlags = 0;

// A session keeps its features across a takeover, and the daemon that takes
// it over may be an older version that does not know all of them. A feature
// that a session cannot do without needs a TakeoverCapabilities bit that
// FSKitRpcChannel::canTakeover() checks, which refuses the restart before it
// begins. Every other feature must still work against a daemon that does not
// know it.
inline constexpr uint64_t kFeatureInvalidationAcks = 1 << 0;
inline constexpr uint64_t kFeatureMutationDeadlines = 1 << 2;

enum class FrameKind : uint8_t {
  Request = 1,
  Response = 2,
  Notification = 3,
  Acknowledgement = 4,
};

enum class Opcode : uint16_t {
  Hello = 1,
  Ping = 2,
  GetAttributes = 10,
  SetAttributes = 11,
  Lookup = 12,
  VerifyRoot = 13,
  ReadDirectory = 14,
  ReadLink = 20,
  Read = 21,
  Write = 22,
  Fsync = 23,
  Create = 30,
  Mkdir = 31,
  Symlink = 32,
  MakeSocket = 33,
  Remove = 40,
  Rmdir = 41,
  Rename = 42,
  Reclaim = 50,
  InvalidationBatch = 60,
  InvalidationAck = 61,
};

struct FrameHeader {
  FrameKind kind;
  Opcode opcode;
  uint16_t flags{0};
  uint64_t requestId{0};
  /** Length of the Protobuf message that follows the header. */
  uint32_t payloadLength{0};
  /**
   * Length of the raw bulk bytes that follow the Protobuf payload. Version 1
   * permits raw bytes only on Read responses and Write requests; every other
   * frame must set zero. decodeFrameHeader() checks the 4 MiB frame cap and
   * leaves the per-opcode raw-length rule to the session layer.
   */
  uint32_t rawLength{0};
  uint32_t error{0};

  bool operator==(const FrameHeader&) const = default;
};

enum class FrameDecodeError {
  InvalidHeaderLength,
  InvalidMagic,
  UnsupportedVersion,
  InvalidKind,
  InvalidReserved,
  InvalidOpcode,
  UnsupportedFlags,
  PayloadTooLarge,
};

struct FrameDecodeResult {
  FrameHeader header{};
  FrameDecodeError error{FrameDecodeError::InvalidHeaderLength};
  bool hasValue{false};
};

std::array<uint8_t, kFrameHeaderSize> encodeFrameHeader(
    const FrameHeader& header);

FrameDecodeResult decodeFrameHeader(std::span<const uint8_t> bytes);

} // namespace facebook::eden::fskit::rpc
