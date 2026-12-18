/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <folly/FileUtil.h>
#include <folly/executors/ManualExecutor.h>
#include <folly/testing/TestUtil.h>
#include <gtest/gtest.h>
#include <filesystem>
#include <memory>
#include <optional>

#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/inodes/test/OverlayTestUtil.h"
#include "eden/fs/service/EdenStateDir.h"
#include "eden/fs/service/HeartbeatManager.h"

using namespace facebook::eden;

TEST(HeartbeatManagerTest, emptyHeartbeatFileLeftByAnInterruptedWrite) {
  folly::test::TemporaryDirectory tmp;
  EdenStateDir stateDir{canonicalPath(tmp.path().string())};
  auto leftover = tmp.path() / "heartbeat_1.AbCdEf";
  ASSERT_TRUE(folly::writeFile(std::string{}, leftover.c_str()));
  auto manager = std::make_shared<HeartbeatManager>(
      stateDir, makeTestEdenFsEventsLogger());
  folly::ManualExecutor executor;

  EXPECT_TRUE(manager->checkForPreviousHeartbeat(
      false, std::nullopt, false, &executor));
  executor.drain();

  EXPECT_FALSE(std::filesystem::exists(leftover.string()));
}

#ifdef __linux__
TEST(HeartbeatManagerTest, systemdLingerIsTheUsersFileInTheLingerDir) {
  folly::test::TemporaryDirectory tmp;
  auto lingerDir = canonicalPath(tmp.path().string());
  ASSERT_TRUE(folly::writeFile(std::string{}, (tmp.path() / "alice").c_str()));

  EXPECT_EQ(hasSystemdLinger(lingerDir, "alice"), std::optional<bool>{true});
  EXPECT_EQ(hasSystemdLinger(lingerDir, "bob"), std::optional<bool>{false});
  EXPECT_EQ(hasSystemdLinger(lingerDir, ""), std::nullopt);
}

TEST(HeartbeatManagerTest, systemdLingerIsUnknownWhenTheCheckFails) {
  folly::test::TemporaryDirectory tmp;
  // A symlink to itself in place of the linger directory makes the stat of
  // <dir>/<user> fail with ELOOP. exists() treats only ENOENT and ENOTDIR as
  // a missing file.
  auto loop = tmp.path() / "linger";
  std::filesystem::create_symlink(loop, loop);

  EXPECT_EQ(
      hasSystemdLinger(canonicalPath(loop.string()), "alice"), std::nullopt);
}
#endif
