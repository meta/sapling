/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"

#include <type_traits>

namespace facebook::eden::fskit::rpc {
namespace {

template <typename T>
void storeLittleEndian(uint8_t* destination, T value) {
  static_assert(std::is_unsigned_v<T>);
  for (size_t index = 0; index < sizeof(T); ++index) {
    destination[index] = static_cast<uint8_t>(value >> (index * 8));
  }
}

template <typename T>
T loadLittleEndian(const uint8_t* source) {
  static_assert(std::is_unsigned_v<T>);
  T value = 0;
  for (size_t index = 0; index < sizeof(T); ++index) {
    value |= static_cast<T>(source[index]) << (index * 8);
  }
  return value;
}

bool isValidKind(uint8_t kind) {
  return kind >= static_cast<uint8_t>(FrameKind::Request) &&
      kind <= static_cast<uint8_t>(FrameKind::Acknowledgement);
}

bool isValidOpcode(uint16_t opcode) {
  switch (static_cast<Opcode>(opcode)) {
    case Opcode::Hello:
    case Opcode::Ping:
    case Opcode::GetAttributes:
    case Opcode::SetAttributes:
    case Opcode::Lookup:
    case Opcode::VerifyRoot:
    case Opcode::ReadDirectory:
    case Opcode::ReadLink:
    case Opcode::Read:
    case Opcode::Write:
    case Opcode::Fsync:
    case Opcode::Create:
    case Opcode::Mkdir:
    case Opcode::Symlink:
    case Opcode::MakeSocket:
    case Opcode::Remove:
    case Opcode::Rmdir:
    case Opcode::Rename:
    case Opcode::Reclaim:
    case Opcode::InvalidationBatch:
    case Opcode::InvalidationAck:
      return true;
  }
  return false;
}

FrameDecodeResult decodeError(FrameDecodeError error) {
  return FrameDecodeResult{.error = error};
}

} // namespace

std::array<uint8_t, kFrameHeaderSize> encodeFrameHeader(
    const FrameHeader& header) {
  std::array<uint8_t, kFrameHeaderSize> bytes{};
  storeLittleEndian<uint32_t>(bytes.data(), kFrameMagic);
  storeLittleEndian<uint16_t>(bytes.data() + 4, kProtocolVersion);
  bytes[6] = static_cast<uint8_t>(header.kind);
  bytes[7] = 0;
  storeLittleEndian<uint16_t>(
      bytes.data() + 8, static_cast<uint16_t>(header.opcode));
  storeLittleEndian<uint16_t>(bytes.data() + 10, header.flags);
  storeLittleEndian<uint64_t>(bytes.data() + 12, header.requestId);
  storeLittleEndian<uint32_t>(bytes.data() + 20, header.payloadLength);
  storeLittleEndian<uint32_t>(bytes.data() + 24, header.rawLength);
  storeLittleEndian<uint32_t>(bytes.data() + 28, header.error);
  return bytes;
}

FrameDecodeResult decodeFrameHeader(std::span<const uint8_t> bytes) {
  if (bytes.size() != kFrameHeaderSize) {
    return decodeError(FrameDecodeError::InvalidHeaderLength);
  }
  if (loadLittleEndian<uint32_t>(bytes.data()) != kFrameMagic) {
    return decodeError(FrameDecodeError::InvalidMagic);
  }
  if (loadLittleEndian<uint16_t>(bytes.data() + 4) != kProtocolVersion) {
    return decodeError(FrameDecodeError::UnsupportedVersion);
  }
  if (!isValidKind(bytes[6])) {
    return decodeError(FrameDecodeError::InvalidKind);
  }
  if (bytes[7] != 0) {
    return decodeError(FrameDecodeError::InvalidReserved);
  }

  const auto opcode = loadLittleEndian<uint16_t>(bytes.data() + 8);
  if (!isValidOpcode(opcode)) {
    return decodeError(FrameDecodeError::InvalidOpcode);
  }

  const auto flags = loadLittleEndian<uint16_t>(bytes.data() + 10);
  if ((flags & ~kKnownFlags) != 0) {
    return decodeError(FrameDecodeError::UnsupportedFlags);
  }

  const auto payloadLength = loadLittleEndian<uint32_t>(bytes.data() + 20);
  const auto rawLength = loadLittleEndian<uint32_t>(bytes.data() + 24);
  if (payloadLength > kMaximumFrameBytes - kFrameHeaderSize ||
      rawLength > kMaximumFrameBytes - kFrameHeaderSize - payloadLength) {
    return decodeError(FrameDecodeError::PayloadTooLarge);
  }

  return FrameDecodeResult{
      .header =
          FrameHeader{
              .kind = static_cast<FrameKind>(bytes[6]),
              .opcode = static_cast<Opcode>(opcode),
              .flags = flags,
              .requestId = loadLittleEndian<uint64_t>(bytes.data() + 12),
              .payloadLength = payloadLength,
              .rawLength = rawLength,
              .error = loadLittleEndian<uint32_t>(bytes.data() + 28),
          },
      .hasValue = true,
  };
}

} // namespace facebook::eden::fskit::rpc
