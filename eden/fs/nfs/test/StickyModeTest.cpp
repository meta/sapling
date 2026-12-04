/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <gtest/gtest.h>

#include "eden/fs/nfs/NfsUtils.h"

namespace facebook::eden {

TEST(StickyModeTest, sticky_bit_maps_to_declared_wire_bit) {
  EXPECT_EQ(0x200u, modeToNfsMode(S_ISVTX));
}

TEST(StickyModeTest, sticky_directory_preserves_rwx_bits) {
  EXPECT_EQ(01777u, modeToNfsMode(S_IFDIR | S_ISVTX | 0777));
}

TEST(StickyModeTest, sticky_combines_with_other_special_bits) {
  EXPECT_EQ(
      07754u, modeToNfsMode(S_IFDIR | S_ISVTX | S_ISUID | S_ISGID | 0754));
}

TEST(StickyModeTest, populated_stat_preserves_sticky_and_other_fields) {
  struct stat input{};
  input.st_mode = S_IFDIR | S_ISVTX | 0777;
  input.st_nlink = 2;
  input.st_uid = 12;
  input.st_gid = 34;
  input.st_size = 4096;
  input.st_blocks = 8;
  input.st_dev = 5;
  input.st_ino = 6;
#ifdef __linux__
  input.st_atim = timespec{11, 12};
  input.st_mtim = timespec{13, 14};
  input.st_ctim = timespec{15, 16};
#elif defined(__APPLE__)
  input.st_atimespec = timespec{11, 12};
  input.st_mtimespec = timespec{13, 14};
  input.st_ctimespec = timespec{15, 16};
#endif

  const fattr3 expected{
      ftype3::NF3DIR,
      01777u,
      2,
      12,
      34,
      4096,
      4096,
      specdata3{0, 0},
      5,
      6,
      nfstime3{11, 12},
      nfstime3{13, 14},
      nfstime3{15, 16}};
  EXPECT_EQ(expected, statToFattr3(input));
}

TEST(StickyModeTest, modes_without_sticky_keep_existing_mapping) {
  EXPECT_EQ(0u, modeToNfsMode(0));
  EXPECT_EQ(0754u, modeToNfsMode(0754));
  EXPECT_EQ(04754u, modeToNfsMode(S_ISUID | 0754));
  EXPECT_EQ(02754u, modeToNfsMode(S_ISGID | 0754));
  EXPECT_EQ(06754u, modeToNfsMode(S_ISUID | S_ISGID | 0754));
}

TEST(StickyModeTest, file_type_bits_do_not_become_mode_bits) {
  EXPECT_EQ(0754u, modeToNfsMode(S_IFDIR | 0754));
  EXPECT_EQ(0754u, modeToNfsMode(S_IFREG | 0754));
}

} // namespace facebook::eden
