/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <folly/Range.h>
#include <folly/logging/xlog.h>
#include <gtest/gtest.h>
#include <memory>

#include "eden/common/utils/IDGen.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/model/EmbeddedMetadata.h"
#include "eden/fs/model/Hash.h"
#include "eden/fs/store/sl/SaplingObjectId.h"
#include "eden/fs/telemetry/EdenStats.h"

using namespace facebook::eden;

TEST(SlOidTest, test_moved_from_and_empty_hash_compare_the_same) {
  EdenStats stats;
  SlOid from{
      kEmptySha1,
      RelativePathPiece{"this is a long enough string to push past SSO"}};
  SlOid{std::move(from)};

  // @lint-ignore CLANGTIDY bugprone-use-after-move
  EXPECT_EQ(SlOid{}.path(), from.path());
  EXPECT_EQ(SlOid{}.node(), from.node());

  SlOid zero{kZeroHash, RelativePathPiece{}};
  EXPECT_EQ(SlOid{}.path(), zero.path());
  EXPECT_EQ(SlOid{}.node(), zero.node());
}

TEST(SlOidTest, round_trip_with_path) {
  EdenStats stats;
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};

  {
    auto proxy1 = SlOid{hash, RelativePathPiece{}};
    EXPECT_EQ(hash, proxy1.node());
    EXPECT_EQ(RelativePathPiece{}, proxy1.path());
  }
  {
    auto proxy2 = SlOid{hash, RelativePathPiece{"some/longish/path"}};
    EXPECT_EQ(hash, proxy2.node());
    EXPECT_EQ(RelativePathPiece{"some/longish/path"}, proxy2.path());
  }
}

TEST(SlOidTest, round_trip_without_path) {
  EdenStats stats;
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};

  auto proxy = SlOid{hash};
  EXPECT_EQ(hash, proxy.node());
  EXPECT_EQ(RelativePathPiece{}, proxy.path());
}

TEST(SlOidTest, an_id_without_a_type_byte_is_not_valid) {
  // A 20 byte node with nothing in front of it.
  const ObjectId bare{folly::fbstring(20, '\x01')};
  EXPECT_FALSE(SlOid::hasValidType(bare));
  EXPECT_THROW(SlOid{bare}, std::invalid_argument);
}

namespace {
// The bytes after the type byte and the metadata of a SaplingObjectId.
std::string nodeAndPath(const Hash20& node, std::string_view path) {
  const auto bytes = node.getBytes();
  std::string result{reinterpret_cast<const char*>(bytes.data()), bytes.size()};
  result += path;
  return result;
}
} // namespace

TEST(SlOidTest, an_id_with_metadata_has_its_node_and_path_after_the_metadata) {
  const Hash20 hash{
      folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  EmbeddedMetadata metadata;
  metadata.size = 7;
  metadata.sha1 = Hash20::sha1(folly::StringPiece{"contents"});

  const auto withPath = makeObjectId(
      SlOid::TYPE_HG_ID_WITH_PATH,
      metadata,
      folly::ByteRange{folly::StringPiece{nodeAndPath(hash, "some/path")}});
  EXPECT_TRUE(SlOid::hasValidType(withPath));
  const SlOid slOid{withPath};
  EXPECT_EQ(hash, slOid.node());
  EXPECT_EQ(RelativePathPiece{"some/path"}, slOid.path());
  const SlOidView view{withPath};
  EXPECT_EQ(hash, view.node());
  EXPECT_EQ(RelativePathPiece{"some/path"}, view.path());
  EXPECT_EQ(
      "node=0123456789abcdef0123456789abcdef01234567 path=some/path",
      fmt::format("{}", slOid));

  const auto withoutPath =
      makeObjectId(SlOid::TYPE_HG_ID_NO_PATH, metadata, hash.getBytes());
  EXPECT_TRUE(SlOid::hasValidType(withoutPath));
  EXPECT_EQ(hash, SlOid{withoutPath}.node());
  EXPECT_EQ(RelativePathPiece{}, SlOid{withoutPath}.path());
}

TEST(SlOidTest, an_id_with_metadata_and_no_whole_node_is_not_valid) {
  const Hash20 hash{
      folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  EmbeddedMetadata metadata;
  metadata.size = 7;

  const auto shortNode = makeObjectId(
      SlOid::TYPE_HG_ID_WITH_PATH,
      metadata,
      hash.getBytes().subpiece(0, Hash20::RAW_SIZE - 1));
  EXPECT_FALSE(SlOid::hasValidType(shortNode));
  EXPECT_THROW(SlOid{shortNode}, std::invalid_argument);

  // An id of this type ends with its node.
  const auto withPath = makeObjectId(
      SlOid::TYPE_HG_ID_NO_PATH,
      metadata,
      folly::ByteRange{folly::StringPiece{nodeAndPath(hash, "some/path")}});
  EXPECT_THROW(SlOid{withPath}, std::invalid_argument);
}

TEST(SlOidTest, an_id_with_a_malformed_metadata_block_is_not_valid) {
  // The metadata block claims 127 bytes, more than the id has. What follows
  // would pass for a node and a path.
  std::string bytes{"\x41\x7f", 2};
  bytes.append(Hash20::RAW_SIZE, 'n');
  bytes.append("dir/file");
  const ObjectId id{folly::ByteRange{folly::StringPiece{bytes}}};

  EXPECT_FALSE(SlOid::hasValidType(id));
  EXPECT_THROW(SlOid{id}, std::invalid_argument);
  EXPECT_THROW(SlOidView{id}, std::invalid_argument);
}

TEST(SlOidViewTest, construct_from_objectid_with_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  auto slOid = SlOid{hash, RelativePathPiece{"some/path"}};
  auto oid = std::move(slOid).oid();

  SlOidView view{oid};
  EXPECT_EQ(hash, view.node());
  EXPECT_EQ(RelativePathPiece{"some/path"}, view.path());
}

TEST(SlOidViewTest, construct_from_objectid_no_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  auto slOid = SlOid{hash};
  auto oid = std::move(slOid).oid();

  SlOidView view{oid};
  EXPECT_EQ(hash, view.node());
  EXPECT_EQ(RelativePathPiece{}, view.path());
}

TEST(SlOidViewTest, construct_from_byte_range) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  auto slOid = SlOid{hash, RelativePathPiece{"test/path"}};
  auto oid = std::move(slOid).oid();

  SlOidView view{oid.getBytes()};
  EXPECT_EQ(hash, view.node());
  EXPECT_EQ(RelativePathPiece{"test/path"}, view.path());
}

TEST(SlOidTest, format_without_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash};
  auto formatted = fmt::format("{}", oid);
  EXPECT_EQ("node=0123456789abcdef0123456789abcdef01234567", formatted);
}

TEST(SlOidTest, format_with_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash, RelativePathPiece{"some/path/to/file.txt"}};
  auto formatted = fmt::format("{}", oid);
  EXPECT_EQ(
      "node=0123456789abcdef0123456789abcdef01234567 path=some/path/to/file.txt",
      formatted);
}

TEST(SlOidTest, format_view_without_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash};
  ObjectId obj = std::move(oid).oid();
  SaplingObjectIdView view{obj};
  auto formatted = fmt::format("{}", view);
  EXPECT_EQ("node=0123456789abcdef0123456789abcdef01234567", formatted);
}

TEST(SlOidTest, format_view_with_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash, RelativePathPiece{"some/path/to/file.txt"}};
  ObjectId obj = std::move(oid).oid();
  SaplingObjectIdView view{obj};
  auto formatted = fmt::format("{}", view);
  EXPECT_EQ(
      "node=0123456789abcdef0123456789abcdef01234567 path=some/path/to/file.txt",
      formatted);
}

TEST(SlOidTest, format_with_empty_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash, RelativePathPiece{}};
  auto formatted = fmt::format("{}", oid);
  EXPECT_EQ("node=0123456789abcdef0123456789abcdef01234567 path=", formatted);
}

TEST(SlOidTest, format_view_with_empty_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  SaplingObjectId oid{hash, RelativePathPiece{}};
  ObjectId obj = std::move(oid).oid();
  SaplingObjectIdView view{obj};
  auto formatted = fmt::format("{}", view);
  EXPECT_EQ("node=0123456789abcdef0123456789abcdef01234567 path=", formatted);
}

TEST(SlOidTest, view_and_construct_from_view_roundtrip) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  auto original = SlOid{hash, RelativePathPiece{"test/path"}};

  SlOidView view = original.view();
  SlOid reconstructed{view};

  EXPECT_EQ(original.node(), reconstructed.node());
  EXPECT_EQ(original.path(), reconstructed.path());
  EXPECT_EQ(original.data(), reconstructed.data());
}

TEST(SlOidTest, view_method_no_path) {
  Hash20 hash{folly::StringPiece{"0123456789abcdef0123456789abcdef01234567"}};
  auto slOid = SlOid{hash};

  SlOidView view = slOid.view();
  EXPECT_EQ(hash, view.node());
  EXPECT_EQ(RelativePathPiece{}, view.path());
}
