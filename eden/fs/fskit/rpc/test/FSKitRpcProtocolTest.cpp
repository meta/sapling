/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <gtest/gtest.h>

#include <array>
#include <limits>
#include <string>
#include <string_view>

#include "eden/fs/fskit/rpc/FSKitRpc.pb.h"
#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"

namespace facebook::eden::fskit::rpc {
namespace {

uint64_t fnv1a64(std::string_view bytes) {
  uint64_t hash = 0xcbf29ce484222325;
  for (const auto byte : bytes) {
    hash ^= static_cast<uint8_t>(byte);
    hash *= 0x100000001b3;
  }
  return hash;
}

v1::Attributes
makeAttributes(uint64_t inode, v1::FileType type, uint64_t size) {
  v1::Attributes attributes;
  attributes.set_inode(inode);
  attributes.set_type(type);
  attributes.set_mode(type == v1::FILE_TYPE_DIRECTORY ? 0040755 : 0100644);
  attributes.set_link_count(type == v1::FILE_TYPE_DIRECTORY ? 2 : 1);
  attributes.set_uid(501);
  attributes.set_gid(20);
  attributes.set_size(size);
  attributes.set_allocated_bytes(4096);
  for (auto* timestamp :
       {attributes.mutable_access_time(),
        attributes.mutable_modification_time(),
        attributes.mutable_change_time()}) {
    timestamp->set_seconds(1700000000 + inode % 100);
    timestamp->set_nanoseconds(123456789);
  }
  return attributes;
}

TEST(FSKitRpcProtocolTest, frameHeaderHasStableLittleEndianEncoding) {
  const FrameHeader header{
      .kind = FrameKind::Response,
      .opcode = Opcode::ReadDirectory,
      .requestId = 0x0102030405060708,
      .payloadLength = 0x00123456,
      .rawLength = 0x000a0b0c,
      .error = 5,
  };

  const std::array<uint8_t, kFrameHeaderSize> expected{
      0x45, 0x52, 0x50, 0x43, 0x01, 0x00, 0x02, 0x00, 0x0e, 0x00, 0x00,
      0x00, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01, 0x56, 0x34,
      0x12, 0x00, 0x0c, 0x0b, 0x0a, 0x00, 0x05, 0x00, 0x00, 0x00,
  };

  EXPECT_EQ(expected, encodeFrameHeader(header));
  const auto decoded = decodeFrameHeader(expected);
  ASSERT_TRUE(decoded.hasValue);
  EXPECT_EQ(header, decoded.header);
}

TEST(FSKitRpcProtocolTest, rejectsUnknownOpcode) {
  auto bytes = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Request,
          .opcode = static_cast<Opcode>(0xffff),
      });

  const auto decoded = decodeFrameHeader(bytes);

  EXPECT_FALSE(decoded.hasValue);
  EXPECT_EQ(FrameDecodeError::InvalidOpcode, decoded.error);
}

TEST(FSKitRpcProtocolTest, rejectsUnsupportedFlags) {
  auto bytes = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Request,
          .opcode = Opcode::Read,
          .flags = 1,
      });

  const auto decoded = decodeFrameHeader(bytes);

  EXPECT_FALSE(decoded.hasValue);
  EXPECT_EQ(FrameDecodeError::UnsupportedFlags, decoded.error);
}

TEST(FSKitRpcProtocolTest, rejectsPayloadOverFrameLimit) {
  auto bytes = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Request,
          .opcode = Opcode::Read,
          .payloadLength = kMaximumFrameBytes - kFrameHeaderSize + 1,
      });

  const auto decoded = decodeFrameHeader(bytes);

  EXPECT_FALSE(decoded.hasValue);
  EXPECT_EQ(FrameDecodeError::PayloadTooLarge, decoded.error);
}

TEST(FSKitRpcProtocolTest, rejectsPayloadPlusRawOverFrameLimit) {
  auto bytes = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Response,
          .opcode = Opcode::Read,
          .payloadLength = kMaximumFrameBytes - kFrameHeaderSize,
          .rawLength = 1,
      });

  const auto decoded = decodeFrameHeader(bytes);

  EXPECT_FALSE(decoded.hasValue);
  EXPECT_EQ(FrameDecodeError::PayloadTooLarge, decoded.error);
}

TEST(FSKitRpcProtocolTest, rejectsMalformedHeaderFields) {
  const auto expectError = [](std::span<const uint8_t> bytes,
                              FrameDecodeError expected) {
    const auto decoded = decodeFrameHeader(bytes);
    EXPECT_FALSE(decoded.hasValue);
    EXPECT_EQ(expected, decoded.error);
  };

  const auto valid = encodeFrameHeader(
      FrameHeader{.kind = FrameKind::Request, .opcode = Opcode::Ping});

  const std::array<uint8_t, kFrameHeaderSize - 1> shortHeader{};
  const std::array<uint8_t, kFrameHeaderSize + 1> longHeader{};
  expectError(shortHeader, FrameDecodeError::InvalidHeaderLength);
  expectError(longHeader, FrameDecodeError::InvalidHeaderLength);

  auto badMagic = valid;
  badMagic[0] ^= 0xff;
  expectError(badMagic, FrameDecodeError::InvalidMagic);

  auto badVersion = valid;
  badVersion[4] = 2;
  expectError(badVersion, FrameDecodeError::UnsupportedVersion);

  for (const uint8_t kind : {uint8_t{0}, uint8_t{5}}) {
    auto badKind = valid;
    badKind[6] = kind;
    expectError(badKind, FrameDecodeError::InvalidKind);
  }

  auto badReserved = valid;
  badReserved[7] = 1;
  expectError(badReserved, FrameDecodeError::InvalidReserved);

  const auto maxPayload = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Request,
          .opcode = Opcode::Read,
          .payloadLength = std::numeric_limits<uint32_t>::max(),
      });
  expectError(maxPayload, FrameDecodeError::PayloadTooLarge);

  const auto overflowRaw = encodeFrameHeader(
      FrameHeader{
          .kind = FrameKind::Response,
          .opcode = Opcode::Read,
          .payloadLength = 1,
          .rawLength = std::numeric_limits<uint32_t>::max(),
      });
  expectError(overflowRaw, FrameDecodeError::PayloadTooLarge);
}

TEST(FSKitRpcProtocolTest, helloRequestMatchesCrossLanguageGoldenBytes) {
  v1::HelloRequest hello;
  hello.set_minimum_version(1);
  hello.set_maximum_version(1);
  hello.set_features(kFeatureInvalidationAcks | kFeatureMutationDeadlines);
  hello.set_maximum_frame_bytes(kMaximumFrameBytes);
  hello.set_maximum_read_bytes(kMaximumReadBytes);
  hello.set_maximum_write_bytes(kMaximumWriteBytes);

  const std::string expected{
      "\x08\x01\x10\x01\x18\x05\x20\x80\x80\x80\x02"
      "\x28\x80\x80\x40\x30\x80\x80\x40",
      19};

  EXPECT_EQ(expected, hello.SerializeAsString());
}

TEST(FSKitRpcProtocolTest, preservesUnknownOptionalFields) {
  const std::string encoded{"\x08\x01\xa0\x06\x07", 5};
  v1::HelloRequest hello;

  ASSERT_TRUE(hello.ParseFromString(encoded));
  EXPECT_EQ(1, hello.minimum_version());
  EXPECT_EQ(encoded, hello.SerializeAsString());
}

TEST(FSKitRpcProtocolTest, representativePayloadsMatchGoldenHashes) {
  v1::LookupResponse lookup;
  *lookup.mutable_attributes() = makeAttributes(42, v1::FILE_TYPE_REGULAR, 420);
  lookup.set_reference_count(1);

  v1::ReadDirectoryResponse readdir;
  for (uint64_t index = 0; index < 256; ++index) {
    auto* entry = readdir.add_entries();
    entry->set_inode(1000 + index);
    auto suffix = std::to_string(index);
    entry->set_name("entry-" + std::string(3 - suffix.size(), '0') + suffix);
    entry->set_cookie(index + 1);
    entry->set_type(v1::FILE_TYPE_REGULAR);
    *entry->mutable_attributes() =
        makeAttributes(1000 + index, v1::FILE_TYPE_REGULAR, index * 17 + 1);
  }
  readdir.set_verifier(0x1122334455667788);
  readdir.set_eof(true);

  v1::RenameResponse rename;
  *rename.mutable_moved_attributes() =
      makeAttributes(42, v1::FILE_TYPE_REGULAR, 420);
  *rename.mutable_source_parent_attributes() =
      makeAttributes(2, v1::FILE_TYPE_DIRECTORY, 4096);
  *rename.mutable_destination_parent_attributes() =
      makeAttributes(3, v1::FILE_TYPE_DIRECTORY, 4096);
  *rename.mutable_overwritten_attributes() =
      makeAttributes(84, v1::FILE_TYPE_REGULAR, 840);

  // Read data rides as raw frame bytes, so the Protobuf response carries
  // only the post-operation attributes.
  v1::ReadResponse read;
  *read.mutable_attributes() = makeAttributes(42, v1::FILE_TYPE_REGULAR, 420);

  const auto lookupBytes = lookup.SerializeAsString();
  const auto readdirBytes = readdir.SerializeAsString();
  const auto renameBytes = rename.SerializeAsString();
  const auto readBytes = read.SerializeAsString();
  EXPECT_EQ(64, lookupBytes.size());
  EXPECT_EQ(0x0fed25c9042872f2, fnv1a64(lookupBytes));
  EXPECT_EQ(21381, readdirBytes.size());
  EXPECT_EQ(0x197982bb40b4299b, fnv1a64(readdirBytes));
  EXPECT_EQ(248, renameBytes.size());
  EXPECT_EQ(0x3c539574328bd3a2, fnv1a64(renameBytes));
  EXPECT_EQ(62, readBytes.size());
  EXPECT_EQ(0x533f936ce675f535, fnv1a64(readBytes));
}

} // namespace
} // namespace facebook::eden::fskit::rpc
