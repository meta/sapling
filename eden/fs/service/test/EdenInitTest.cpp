/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/service/EdenInit.h"

#include <fmt/format.h>
#include <folly/testing/TestUtil.h>
#include <gflags/gflags.h>
#include <gtest/gtest.h>

#include "eden/common/utils/FileUtils.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/common/utils/UserInfo.h"
#include "eden/fs/config/EdenConfig.h"

DECLARE_string(edenDir);

using folly::test::TemporaryDirectory;
using namespace facebook::eden;
using namespace facebook::eden::path_literals;

namespace {

constexpr std::string_view kSwitchOn =
    "[config]\n"
    "edenconfig-read-state-dir = true\n"
    "enable-config-manager = true\n"
    "config-manager-dry-run = false\n";

class EdenInitTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ensureDirectoryExists(etcEdenDir_);
    FLAGS_etcEdenDir = etcEdenDir_.asString();
    FLAGS_configPath = (root_ + "edenrc"_pc).asString();
    FLAGS_edenDir = stateDir_.asString();
  }

  void writeConfig(AbsolutePathPiece path, std::string_view content) {
    writeFile(path, folly::StringPiece{content}).value();
  }

  /**
   * Writes the state-directory file with `treecache:minimum-items = "64"`.
   * Checks that `getEdenConfig()` reads this value from that file.
   */
  void expectStateDirConfig() {
    const auto path = stateDir_ + kStateDirDynamicConfigPath;
    ensureDirectoryExists(path.dirname());
    writeConfig(path, "[treecache]\nminimum-items = \"64\"\n");

    const auto data = getConfig()->toThriftConfigData();

    const auto& value = data.values()->at("treecache:minimum-items");
    EXPECT_EQ("64", *value.parsedValue());
    EXPECT_EQ(absolutePathToThrift(path), *value.sourcePath());
  }

  std::unique_ptr<EdenConfig> getConfig() {
    auto identity = UserInfo::lookup();
    return getEdenConfig(identity);
  }

  gflags::FlagSaver flagSaver_;
  TemporaryDirectory tmp_{"eden_init_test_"};
  AbsolutePath root_{realpath(tmp_.path().string())};
  AbsolutePath etcEdenDir_{root_ + "etc-eden"_pc};
  AbsolutePath stateDir_{root_ + "state"_pc};
};

} // namespace

TEST_F(EdenInitTest, edenDirFlagSetsTheStateDir) {
  writeConfig(
      etcEdenDir_ + "edenfs.rc"_pc,
      fmt::format("[core]\nedenDirectory = '{}'\n", root_ + "system-state"_pc));
  FLAGS_edenDir = stateDir_.asString();

  EXPECT_EQ(stateDir_.asString(), getConfig()->edenDir.getValue().asString());
}

TEST_F(EdenInitTest, userConfigSetsTheStateDir) {
  FLAGS_edenDir.clear();
  writeConfig(
      etcEdenDir_ + "edenfs.rc"_pc,
      fmt::format("[core]\nedenDirectory = '{}'\n", root_ + "system-state"_pc));
  writeConfig(
      root_ + "edenrc"_pc,
      fmt::format("[core]\nedenDirectory = '{}'\n", stateDir_));

  EXPECT_EQ(stateDir_.asString(), getConfig()->edenDir.getValue().asString());
}

TEST_F(EdenInitTest, stateDirIgnoresTheDynamicConfig) {
  FLAGS_edenDir.clear();
  writeConfig(
      etcEdenDir_ + "edenfs.rc"_pc,
      fmt::format("[core]\nedenDirectory = '{}'\n", stateDir_));
  writeConfig(
      etcEdenDir_ + "edenfs_dynamic.rc"_pc,
      fmt::format(
          "[core]\nedenDirectory = '{}'\n", root_ + "dynamic-state"_pc));

  EXPECT_EQ(stateDir_.asString(), getConfig()->edenDir.getValue().asString());
}

TEST_F(EdenInitTest, dynamicConfigSetsOtherValues) {
  const auto path = etcEdenDir_ + "edenfs_dynamic.rc"_pc;
  writeConfig(path, "[treecache]\nminimum-items = \"32\"\n");

  const auto data = getConfig()->toThriftConfigData();

  const auto& value = data.values()->at("treecache:minimum-items");
  EXPECT_EQ("32", *value.parsedValue());
  EXPECT_EQ(absolutePathToThrift(path), *value.sourcePath());
}

TEST_F(EdenInitTest, dynamicConfigComesFromTheStateDirWhenTheSwitchIsOn) {
  writeConfig(
      etcEdenDir_ + "edenfs_dynamic.rc"_pc,
      fmt::format("{}[treecache]\nminimum-items = \"32\"\n", kSwitchOn));

  expectStateDirConfig();
}

TEST_F(EdenInitTest, switchInTheSystemConfigCounts) {
  writeConfig(etcEdenDir_ + "edenfs.rc"_pc, kSwitchOn);
  writeConfig(
      etcEdenDir_ + "edenfs_dynamic.rc"_pc,
      "[treecache]\nminimum-items = \"32\"\n");

  expectStateDirConfig();
}
