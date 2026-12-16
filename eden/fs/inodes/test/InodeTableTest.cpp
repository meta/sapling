/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#ifndef _WIN32

#include "eden/fs/inodes/InodeTable.h"
#include "eden/fs/telemetry/EdenStats.h"

#include <unistd.h>
#include <system_error>

#include <folly/chrono/Conv.h>
#include <folly/testing/TestUtil.h>
#include <folly/testing/TestUtils.h>
#include <gtest/gtest.h>

using namespace facebook::eden;

namespace {
struct InodeTableTest : public ::testing::Test {
  InodeTableTest()
      : tmpDir{"eden_inodetable_"},
        tablePath{(tmpDir.path() / "test.inodes").string()} {}

  folly::test::TemporaryDirectory tmpDir;
  std::string tablePath;
};

struct Int {
  enum { VERSION = 0 };
  /* implicit */ Int(int v) : value(v) {}
  operator int() const {
    return value;
  }

  int value;
};

} // namespace

TEST_F(InodeTableTest, prunesRecordsAtOrAboveInodeLimitOnOpen) {
  {
    auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(9_ino, 90);
    inodeTable->set(2_ino, 20);
    inodeTable->set(5_ino, 50);
    inodeTable->set(4_ino, 40);
  }
  {
    auto inodeTable =
        InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>(), 5_ino);
    EXPECT_EQ(2, inodeTable->getNumPrunedRecordsAtOpen());
    EXPECT_EQ(20, inodeTable->getOrThrow(2_ino));
    EXPECT_EQ(40, inodeTable->getOrThrow(4_ino));
    EXPECT_FALSE(inodeTable->getOptional(5_ino).has_value());
    EXPECT_FALSE(inodeTable->getOptional(9_ino).has_value());
  }

  auto storage = MappedDiskVector<InodeTable<Int>::Entry>::open(tablePath);
  ASSERT_EQ(2, storage.size());
  EXPECT_EQ(2_ino, storage.get(0).inode);
  EXPECT_EQ(4_ino, storage.get(1).inode);
}

TEST_F(InodeTableTest, persists_record) {
  {
    auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(10_ino, 15);
  }

  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  EXPECT_EQ(15, inodeTable->getOrThrow(10_ino));
}

namespace {
struct Small {
  enum { VERSION = 0 };
  uint64_t x;
};
struct Large {
  enum { VERSION = 0 };
  uint64_t x;
  uint64_t y;
};
} // namespace

TEST_F(InodeTableTest, fails_to_load_if_record_changes_size_without_migration) {
  {
    auto inodeTable =
        InodeTable<Small>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(1_ino, {1});
  }

  ASSERT_THROW(
      { InodeTable<Large>::open(tablePath, makeRefPtr<EdenStats>()); },
      std::runtime_error);
}

namespace {
struct OldRecord {
  enum { VERSION = 0 };
  uint32_t x;
  uint32_t y;
};

struct NewRecord {
  enum { VERSION = 1 };

  explicit NewRecord(const OldRecord& old)
      : x{old.x}, y{old.y}, z{old.x + old.y} {}

  uint64_t x;
  uint64_t y;
  uint64_t z;
};
} // namespace

TEST_F(InodeTableTest, migrate_from_one_record_format_to_another) {
  {
    auto inodeTable =
        InodeTable<OldRecord>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(1_ino, {11, 22});
    inodeTable->set(2_ino, {100, 200});
  }

  {
    auto inodeTable = InodeTable<NewRecord>::open<OldRecord>(
        tablePath, makeRefPtr<EdenStats>());
    auto one = inodeTable->getOrThrow(1_ino);
    auto two = inodeTable->getOrThrow(2_ino);

    EXPECT_EQ(11, one.x);
    EXPECT_EQ(22, one.y);
    EXPECT_EQ(33, one.z);
    EXPECT_EQ(100, two.x);
    EXPECT_EQ(200, two.y);
    EXPECT_EQ(300, two.z);
  }
}

namespace {
struct OldVersion {
  enum { VERSION = 0 };
  uint32_t x;
  uint32_t y;
};

struct NewVersion {
  enum { VERSION = 1 };

  explicit NewVersion(const OldVersion& old)
      : x{old.x + old.y}, y{old.x - old.y} {}

  uint32_t x;
  uint32_t y;
};
} // namespace

TEST_F(
    InodeTableTest,
    migrate_from_one_record_format_to_another_even_if_same_size) {
  {
    auto inodeTable =
        InodeTable<OldVersion>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(1_ino, {7, 3});
    inodeTable->set(2_ino, {60, 40});
  }

  {
    auto inodeTable = InodeTable<NewVersion>::open<OldVersion>(
        tablePath, makeRefPtr<EdenStats>());
    auto one = inodeTable->getOrThrow(1_ino);
    auto two = inodeTable->getOrThrow(2_ino);

    EXPECT_EQ(10, one.x);
    EXPECT_EQ(4, one.y);
    EXPECT_EQ(100, two.x);
    EXPECT_EQ(20, two.y);
  }
}

TEST_F(InodeTableTest, populateIfNotSet) {
  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  inodeTable->set(1_ino, 15);

  inodeTable->populateIfNotSet(1_ino, [&] { return 100; });
  inodeTable->populateIfNotSet(2_ino, [&] { return 101; });

  EXPECT_EQ(15, inodeTable->getOrThrow(1_ino));
  EXPECT_EQ(101, inodeTable->getOrThrow(2_ino));
}

TEST_F(InodeTableTest, setDefault) {
  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  EXPECT_EQ(14, inodeTable->setDefault(1_ino, 14));
  EXPECT_EQ(14, inodeTable->setDefault(1_ino, 16));
}

TEST_F(InodeTableTest, modifyOrThrowDoesNotWriteWhenCallbackThrows) {
  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  inodeTable->set(1_ino, 14);

  EXPECT_THROW(
      inodeTable->modifyOrThrow(
          1_ino,
          [](auto& value) {
            value = 16;
            throw std::runtime_error{"test error"};
          }),
      std::runtime_error);
  EXPECT_EQ(14, inodeTable->getOrThrow(1_ino));
}

#if defined(__linux__) && defined(MADV_POPULATE_WRITE)
TEST_F(InodeTableTest, modifyOrThrowHandlesUnavailableBackingPage) {
  if (!sigbus_is_protected()) {
    GTEST_SKIP() << "SIGBUS protection is unavailable";
  }

  auto pageSize = sysconf(_SC_PAGESIZE);
  ASSERT_GT(pageSize, 0);

  const auto truncatedSize = static_cast<size_t>(pageSize);
  const auto targetInodeNumber =
      static_cast<uint64_t>(truncatedSize / sizeof(InodeTable<Int>::Entry) + 2);
  ASSERT_GT(
      (targetInodeNumber - 1) * sizeof(InodeTable<Int>::Entry), truncatedSize);
  const auto targetInode = InodeNumber{targetInodeNumber};

  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  for (uint64_t ino = 1; ino <= targetInodeNumber; ++ino) {
    inodeTable->set(InodeNumber{ino}, static_cast<int>(ino));
  }

  ASSERT_EQ(0, truncate(tablePath.c_str(), static_cast<off_t>(truncatedSize)));

  EXPECT_EXIT(
      {
        if (sigbus_install_handler() != 0) {
          _exit(1);
        }
        try {
          inodeTable->modifyOrThrow(
              targetInode, [targetInodeNumber](auto& value) {
                value = static_cast<int>(targetInodeNumber + 1);
              });
          _exit(2);
        } catch (const std::runtime_error&) {
          _exit(0);
        }
      },
      testing::ExitedWithCode(0),
      "");
}

TEST_F(InodeTableTest, freeInodeHandlesUnavailableBackingPage) {
  if (!sigbus_is_protected()) {
    GTEST_SKIP() << "SIGBUS protection is unavailable";
  }

  auto pageSize = sysconf(_SC_PAGESIZE);
  ASSERT_GT(pageSize, 0);

  const auto truncatedSize = static_cast<size_t>(pageSize);
  const auto targetInodeNumber =
      static_cast<uint64_t>(truncatedSize / sizeof(InodeTable<Int>::Entry) + 2);
  ASSERT_GT(
      (targetInodeNumber - 1) * sizeof(InodeTable<Int>::Entry), truncatedSize);

  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  for (uint64_t ino = 1; ino <= targetInodeNumber; ++ino) {
    inodeTable->set(InodeNumber{ino}, static_cast<int>(ino));
  }

  ASSERT_EQ(0, truncate(tablePath.c_str(), static_cast<off_t>(truncatedSize)));

  EXPECT_EXIT(
      {
        if (sigbus_install_handler() != 0) {
          _exit(1);
        }
        try {
          inodeTable->freeInode(1_ino);
          _exit(2);
        } catch (const std::runtime_error&) {
          _exit(0);
        }
      },
      testing::ExitedWithCode(0),
      "");
}
#endif // defined(__linux__) && defined(MADV_POPULATE_WRITE)

namespace {
void writeTableLeftByCrashInFreeInode(const std::string& tablePath) {
  {
    auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
    inodeTable->set(1_ino, 0);
    inodeTable->set(2_ino, 0);
    inodeTable->set(3_ino, 7);
  }
  auto storage = MappedDiskVector<InodeTable<Int>::Entry>::open(tablePath);
  storage.set(1, storage.get(2));
}
} // namespace

TEST_F(InodeTableTest, prunesRecordsOnOpenAfterCrashInFreeInode) {
  writeTableLeftByCrashInFreeInode(tablePath);
  auto inodeTable =
      InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>(), 2_ino);
  EXPECT_EQ(0, inodeTable->getOrThrow(1_ino));
  EXPECT_FALSE(inodeTable->getOptional(3_ino).has_value());
}

TEST_F(InodeTableTest, freeInodeAfterCrashInFreeInode) {
  writeTableLeftByCrashInFreeInode(tablePath);
  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  inodeTable->freeInode(3_ino);
  EXPECT_FALSE(inodeTable->getOptional(3_ino).has_value());
}

TEST_F(InodeTableTest, freeInodeOfAnotherRecordAfterCrashInFreeInode) {
  writeTableLeftByCrashInFreeInode(tablePath);
  auto inodeTable = InodeTable<Int>::open(tablePath, makeRefPtr<EdenStats>());
  inodeTable->set(3_ino, 9);
  inodeTable->freeInode(1_ino);
  EXPECT_EQ(9, inodeTable->getOrThrow(3_ino));
}

#endif // !_WIN32
