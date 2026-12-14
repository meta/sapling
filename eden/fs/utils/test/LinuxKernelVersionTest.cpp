/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/utils/LinuxKernelVersion.h"

#include <stdexcept>

#include <gtest/gtest.h>

using namespace facebook::eden;

TEST(LinuxKernelVersion, parseLinuxKernelVersion) {
  auto v1 = parseLinuxKernelVersion("6.13.2-0_fbk7");
  EXPECT_EQ(6, v1.major);
  EXPECT_EQ(13, v1.minor);
  EXPECT_EQ(2, v1.patch);
  EXPECT_EQ("6.13.2-0_fbk7", v1.release);

  auto v2 = parseLinuxKernelVersion("5.8");
  EXPECT_EQ(5, v2.major);
  EXPECT_EQ(8, v2.minor);
  EXPECT_EQ(0, v2.patch);
  EXPECT_EQ("5.8", v2.release);

  auto v3 = parseLinuxKernelVersion("5.8-0_fbk1");
  EXPECT_EQ(5, v3.major);
  EXPECT_EQ(8, v3.minor);
  EXPECT_EQ(0, v3.patch);
  EXPECT_EQ("5.8-0_fbk1", v3.release);
}

TEST(LinuxKernelVersion, parseLinuxKernelVersionRejectsInvalidRelease) {
  EXPECT_THROW(parseLinuxKernelVersion(""), std::invalid_argument);
  EXPECT_THROW(parseLinuxKernelVersion("kernel-6.13"), std::invalid_argument);
  EXPECT_THROW(parseLinuxKernelVersion("6"), std::invalid_argument);
  EXPECT_THROW(parseLinuxKernelVersion("6."), std::invalid_argument);
  EXPECT_THROW(parseLinuxKernelVersion("6.x"), std::invalid_argument);
}
