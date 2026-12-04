/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/model/ObjectId.h"

#include <folly/Range.h>
#include <folly/container/Array.h>
#include <folly/lang/Bits.h>
#include <gtest/gtest.h>
#include <thread>
#include <vector>

namespace {

using namespace facebook::eden;
using folly::ByteRange;

TEST(ObjectId, copiesShareBytes) {
  const ObjectId id{"0123456789abcdef0123456789abcdef"};
  // NOLINTNEXTLINE(performance-unnecessary-copy-initialization)
  const ObjectId copy{id};

  EXPECT_EQ(id.getBytes().data(), copy.getBytes().data());
  EXPECT_EQ(id, copy);
}

TEST(ObjectId, moveLeavesSourceEmpty) {
  ObjectId id{"0123456789abcdef0123456789abcdef"};
  const auto* bytes = id.getBytes().data();

  const ObjectId moved{std::move(id)};

  EXPECT_EQ(bytes, moved.getBytes().data());
  // NOLINTNEXTLINE(bugprone-use-after-move)
  EXPECT_EQ(ObjectId{}, id);
}

TEST(ObjectId, emptyIdHasNoStorage) {
  EXPECT_EQ(nullptr, ObjectId{}.getBytes().data());
  EXPECT_EQ(nullptr, ObjectId{""}.getBytes().data());
  EXPECT_EQ(ObjectId{}, ObjectId{""});
}

TEST(ObjectId, createWritesBytesInPlace) {
  const auto id = ObjectId::create(3, [](folly::MutableByteRange out) {
    out[0] = 'a';
    out[1] = 'b';
    out[2] = 'c';
  });

  EXPECT_EQ("abc", id.asString());
}

TEST(ObjectId, orderIsBytewise) {
  EXPECT_TRUE(ObjectId{"ab"}.bytesLess(ObjectId{"abc"}));
  EXPECT_TRUE(ObjectId{"\x7f"}.bytesLess(ObjectId{"\x80"}));
  EXPECT_TRUE(ObjectId{}.bytesLess(ObjectId{"a"}));
  EXPECT_FALSE(ObjectId{"abc"}.bytesLess(ObjectId{"abc"}));
  EXPECT_FALSE(ObjectId{"b"}.bytesLess(ObjectId{"abc"}));
}

TEST(ObjectId, concurrentCopiesKeepBytesAlive) {
  const std::string bytes = "0123456789abcdef0123456789abcdef";
  auto id = std::make_unique<ObjectId>(bytes);

  std::vector<ObjectId> survivors(4);
  std::vector<std::thread> threads;
  threads.reserve(survivors.size());
  for (auto& survivor : survivors) {
    threads.emplace_back([&id, &survivor] {
      for (int i = 0; i < 10000; ++i) {
        survivor = ObjectId{*id};
      }
    });
  }
  for (auto& thread : threads) {
    thread.join();
  }
  id.reset();

  for (const auto& survivor : survivors) {
    EXPECT_EQ(bytes, survivor.asString());
  }
}

TEST(ObjectId, testHashCodeEmpty) {
  EXPECT_EQ(0, ObjectId{}.getHashCode());
}

TEST(ObjectId, testHashCodeExact) {
  auto bytes = folly::make_array<uint8_t>(
      0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0xff, 0xff);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto exactObjectId = ObjectId(byteRange);
  auto hashCode = exactObjectId.getHashCode();
  EXPECT_EQ(hashCode, folly::Endian::big(0x0000ffff0000ffff));
}

TEST(ObjectId, testHashCodeShort) {
  auto bytes = folly::make_array<uint8_t>(0x00, 0xff);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto shortObjectId = ObjectId(byteRange);
  auto hashCode = shortObjectId.getHashCode();
  // May not work correctly on little-endian machines.
  EXPECT_EQ(hashCode, 0xff00);
}

TEST(ObjectId, testHashCodeLong) {
  auto bytes = folly::make_array<uint8_t>(
      // all 1s in binary
      0x01,
      0x01,
      0x01,
      0x01,

      0x01,
      0x01,
      0x01,
      0x01,

      0x02,
      0x02,
      0x02,
      0x02,

      0x02,
      0x02,
      0x02,
      0x02,

      0x04,
      0x04,
      0x04,
      0x04,

      0x04,
      0x04,
      0x04,
      0x04);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto longObjectId = ObjectId(byteRange);
  auto hashCode = longObjectId.getHashCode();
  EXPECT_EQ(hashCode, folly::Endian::big(0x0707070707070707));
}

TEST(ObjectId, testHashCodeNotMod8) {
  auto bytes = folly::make_array<uint8_t>(
      // all 1s in binary
      0xff,
      0xff,
      0xff,
      0xff,

      0xff,
      0xff,
      0xff,
      0xff,

      // all 0s in binary
      0x00,
      0x00,
      0x00,
      0x00);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto notMod8ObjectId = ObjectId(byteRange);
  auto hashCode = notMod8ObjectId.getHashCode();

  // When length of ObjectID is not a multiple of 8, we end up overlapping
  // xor byte ranges. In this case, we'll xor as follows:
  //
  // 0x00 00 00 00 ff ff ff ff
  // 0xff ff ff ff ff ff ff ff ^
  // --------------------------
  // 0xff ff ff ff 00 00 00 00
  //
  EXPECT_EQ(hashCode, 0xffffffff00000000);
}

TEST(ObjectId, testFormattingHashCodeExact) {
  auto bytes = folly::make_array<uint8_t>(
      0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0xff, 0xff);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto exactObjectId = ObjectId(byteRange);
  EXPECT_EQ("0000ffff0000ffff", fmt::to_string(exactObjectId));
}

TEST(ObjectId, testFormattingHashCodeShort) {
  auto bytes = folly::make_array<uint8_t>(0x00, 0xff);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto shortObjectId = ObjectId(byteRange);
  EXPECT_EQ("00ff", fmt::to_string(shortObjectId));
}

TEST(ObjectId, testFormattingHashCodeLong) {
  auto bytes = folly::make_array<uint8_t>(
      0x01,
      0x01,
      0x01,
      0x01,

      0x01,
      0x01,
      0x01,
      0x01,

      0x02,
      0x02,
      0x02,
      0x02,

      0x02,
      0x02,
      0x02,
      0x02,

      0x04,
      0x04,
      0x04,
      0x04,

      0x04,
      0x04,
      0x04,
      0x04);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto longObjectId = ObjectId(byteRange);
  EXPECT_EQ(
      "010101010101010102020202020202020404040404040404",
      fmt::to_string(longObjectId));
}

TEST(ObjectId, testFormattingHashCodeNotMod8) {
  auto bytes = folly::make_array<uint8_t>(
      // all 1s in binary
      0xff,
      0xff,
      0xff,
      0xff,

      0xff,
      0xff,
      0xff,
      0xff,

      // all 0s in binary
      0x00,
      0x00,
      0x00,
      0x00);
  auto byteRange = folly::ByteRange(bytes.data(), bytes.size());
  auto notMod8ObjectId = ObjectId(byteRange);
  EXPECT_EQ("ffffffffffffffff00000000", fmt::to_string(notMod8ObjectId));
}
} // namespace
