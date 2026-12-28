/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/config/DynamicConfigSource.h"

#include <chrono>
#include <cstdio>
#include <filesystem>
#include <future>
#include <initializer_list>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <fmt/format.h>
#include <folly/Range.h>
#include <folly/logging/LogCategory.h>
#include <folly/logging/LogHandler.h>
#include <folly/logging/LogMessage.h>
#include <folly/logging/LoggerDB.h>
#include <folly/logging/testing/TestLogHandler.h>
#include <folly/testing/TestUtil.h>
#include <gtest/gtest.h>

#include "eden/common/utils/FileUtils.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/config/ConfigSource.h"
#include "eden/fs/config/ConfigVariables.h"
#include "eden/fs/config/EdenConfig.h"
#include "eden/fs/config/FileChangeMonitor.h"
#include "eden/fs/config/ReloadableConfig.h"
#include "eden/fs/config/TomlFileConfigSource.h"
#include "eden/fs/config/gen-cpp2/eden_config_types.h"

using folly::test::TemporaryDirectory;
using namespace facebook::eden;
using namespace facebook::eden::path_literals;

namespace {

constexpr size_t kEtcEdenItems = 32;
constexpr size_t kStateDirItems = 64;
constexpr size_t kNewEtcEdenItems = 320;

ConfigVariables testVariables() {
  ConfigVariables variables;
  variables["HOME"] = "/home/testuser";
  variables["USER"] = "testuser";
  variables["USER_ID"] = "0";
  return variables;
}

struct EtcEdenSettings {
  bool readStateDir{true};
  bool enableConfigManager{true};
  bool dryRun{false};
  size_t items{kEtcEdenItems};
};

/** Records the log messages that are written during its lifetime. */
class LogCapture {
 public:
  LogCapture() {
    rootCategory_->addHandler(handler_);
  }

  ~LogCapture() {
    rootCategory_->replaceHandlers(std::move(previousHandlers_));
  }

  LogCapture(const LogCapture&) = delete;
  LogCapture& operator=(const LogCapture&) = delete;

  /** Returns the path of each selected-path line, in log order. */
  std::vector<std::string> selectedPaths() const {
    constexpr std::string_view kPrefix = "Selected dynamic config file: ";
    std::vector<std::string> paths;
    for (const auto& entry : handler_->getMessages()) {
      const auto& message = entry.first.getRawMessage();
      if (message.starts_with(kPrefix)) {
        paths.push_back(message.substr(kPrefix.size()));
      }
    }
    return paths;
  }

 private:
  std::shared_ptr<folly::TestLogHandler> handler_{
      std::make_shared<folly::TestLogHandler>()};
  folly::LogCategory* rootCategory_{folly::LoggerDB::get().getCategory("")};
  std::vector<std::shared_ptr<folly::LogHandler>> previousHandlers_{
      rootCategory_->getHandlers()};
};

/** Starts a second reload after the system file updates the first snapshot. */
class PausingSystemSource final : public ConfigSource {
 public:
  explicit PausingSystemSource(AbsolutePath path)
      : file_{std::move(path), ConfigSourceType::SystemConfig} {}

  ConfigSourceType getSourceType() override {
    return file_.getSourceType();
  }

  std::string getSourcePath() override {
    return file_.getSourcePath();
  }

  FileChangeReason shouldReload() override {
    return file_.shouldReload();
  }

  void reload(const ConfigVariables& vars, ConfigSettingMap& map) override {
    file_.reload(vars, map);
    if (auto* config = std::exchange(onNextRead, nullptr)) {
      std::promise<void> started;
      auto ready = started.get_future();
      second = std::async(
          std::launch::async, [config, signal = std::move(started)]() mutable {
            signal.set_value();
            config->maybeReload();
          });
      ready.wait();
      // Let the second reload finish first if it can. A serialized reload
      // must wait for this call to return.
      second.wait_for(std::chrono::seconds(1));
    }
  }

  ReloadableConfig* onNextRead{nullptr};
  std::future<void> second;

 private:
  TomlFileConfigSource file_;
};

class DynamicConfigSourceTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ensureDirectoryExists(etcEdenDir_);
    ensureDirectoryExists(stateDirPath_.dirname());
  }

  /** Writes the etc eden file with `settings`. */
  void writeEtcEdenFile(EtcEdenSettings settings) {
    writeFile(
        etcEdenPath_,
        folly::StringPiece{fmt::format(
            "[config]\n"
            "edenconfig-read-state-dir = {}\n"
            "enable-config-manager = {}\n"
            "config-manager-dry-run = {}\n"
            "[treecache]\n"
            "minimum-items = \"{}\"\n",
            settings.readStateDir,
            settings.enableConfigManager,
            settings.dryRun,
            settings.items)})
        .value();
  }

  /** Writes the state-directory file with `kStateDirItems`. */
  void writeStateDirFile() {
    writeFile(
        stateDirPath_,
        folly::StringPiece{fmt::format(
            "[treecache]\nminimum-items = \"{}\"\n", kStateDirItems)})
        .value();
  }

  /**
   * Makes the source and a config that uses it. The daemon makes its source
   * when the files are already on disk. So call this function after the test
   * writes the first files.
   */
  std::shared_ptr<const EdenConfig> makeConfig() {
    source_ = std::make_shared<DynamicConfigSource>(
        testVariables(),
        canonicalPath("/home/testuser"),
        etcEdenDir_,
        DynamicConfigSource::Paths{
            .systemConfig = etcEdenDir_ + "edenfs.rc"_pc,
            .etcEdenDynamicConfig = etcEdenPath_,
            .userConfig = userConfigPath_,
            .stateDirDynamicConfig = stateDirPath_});
    return std::make_shared<EdenConfig>(
        testVariables(),
        canonicalPath("/home/testuser"),
        etcEdenDir_,
        EdenConfig::SourceVector{source_});
  }

  void expectEtcEdenFile(const EdenConfig& config) {
    EXPECT_EQ(kEtcEdenItems, config.inMemoryTreeCacheMinimumItems.getValue());
    EXPECT_EQ(absolutePathToThrift(etcEdenPath_), source_->getSourcePath());
    EXPECT_EQ(
        absolutePathToThrift(etcEdenPath_), config.getDynamicConfigPath());
  }

  void expectStateDirFile(const EdenConfig& config) {
    EXPECT_EQ(kStateDirItems, config.inMemoryTreeCacheMinimumItems.getValue());
    EXPECT_EQ(absolutePathToThrift(stateDirPath_), source_->getSourcePath());
    EXPECT_EQ(
        absolutePathToThrift(stateDirPath_), config.getDynamicConfigPath());
  }

  TemporaryDirectory tmp_{"dynamic_config_source_test_"};
  AbsolutePath root_{canonicalPath(tmp_.path().string())};
  AbsolutePath etcEdenDir_{root_ + "etc-eden"_pc};
  AbsolutePath etcEdenPath_{etcEdenDir_ + "edenfs_dynamic.rc"_pc};
  AbsolutePath userConfigPath_{root_ + "edenrc"_pc};
  AbsolutePath stateDirPath_{root_ + "state"_pc + kStateDirDynamicConfigPath};
  std::shared_ptr<DynamicConfigSource> source_;
};

} // namespace

TEST_F(DynamicConfigSourceTest, readsTheEtcEdenFileWhenTheSwitchIsOff) {
  writeEtcEdenFile({.readStateDir = false});
  writeStateDirFile();

  expectEtcEdenFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, readsTheStateDirFileInWriteMode) {
  writeEtcEdenFile({});
  writeStateDirFile();

  expectStateDirFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, readsTheEtcEdenFileInDryRun) {
  writeEtcEdenFile({.dryRun = true});
  writeStateDirFile();

  expectEtcEdenFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, readsTheEtcEdenFileWhenTheConfigManagerIsOff) {
  writeEtcEdenFile({.enableConfigManager = false});
  writeStateDirFile();

  expectEtcEdenFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, readsTheEtcEdenFileWithoutTheStateDirFile) {
  writeEtcEdenFile({});

  expectEtcEdenFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, readsNoFileWithoutTheEtcEdenFile) {
  writeStateDirFile();

  auto config = makeConfig();

  EXPECT_EQ(
      ConfigSourceType::Default,
      config->inMemoryTreeCacheMinimumItems.getSourceType());
  EXPECT_EQ(absolutePathToThrift(etcEdenPath_), source_->getSourcePath());
}

TEST_F(DynamicConfigSourceTest, userConfigCanTurnOffTheSwitch) {
  writeEtcEdenFile({});
  writeStateDirFile();
  writeFile(
      userConfigPath_,
      folly::StringPiece{"[config]\nedenconfig-read-state-dir = false\n"})
      .value();

  expectEtcEdenFile(*makeConfig());
}

TEST_F(DynamicConfigSourceTest, stateDirFileCannotTurnOffTheSwitch) {
  writeEtcEdenFile({});
  writeFile(
      stateDirPath_,
      folly::StringPiece{fmt::format(
          "[config]\n"
          "edenconfig-read-state-dir = false\n"
          "[treecache]\n"
          "minimum-items = \"{}\"\n",
          kStateDirItems)})
      .value();

  auto config = makeConfig();

  expectStateDirFile(*config);
  EXPECT_EQ(nullptr, config->maybeReload());
}

TEST_F(DynamicConfigSourceTest, reloadFollowsAChangeOfTheChoice) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  expectStateDirFile(*config);
  EXPECT_EQ(nullptr, config->maybeReload());

  writeEtcEdenFile({.readStateDir = false});
  auto reloaded = config->maybeReload();
  ASSERT_NE(nullptr, reloaded);
  expectEtcEdenFile(*reloaded);

  // The state-directory file did not change. Only the choice changes.
  writeEtcEdenFile({});
  auto reloadedAgain = reloaded->maybeReload();
  ASSERT_NE(nullptr, reloadedAgain);
  expectStateDirFile(*reloadedAgain);
}

TEST_F(
    DynamicConfigSourceTest,
    reloadFollowsACreateAndADeleteOfTheStateDirFile) {
  writeEtcEdenFile({});
  auto config = makeConfig();
  expectEtcEdenFile(*config);

  writeStateDirFile();
  auto reloaded = config->maybeReload();
  ASSERT_NE(nullptr, reloaded);
  expectStateDirFile(*reloaded);

  ASSERT_EQ(0, std::remove(stateDirPath_.c_str()));
  auto reloadedAgain = reloaded->maybeReload();
  ASSERT_NE(nullptr, reloadedAgain);
  expectEtcEdenFile(*reloadedAgain);
}

TEST_F(DynamicConfigSourceTest, reloadReadsAChangeOfTheChosenFile) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  expectStateDirFile(*config);

  writeFile(stateDirPath_, folly::StringPiece{"[treecache]\n"}).value();
  auto reloaded = config->maybeReload();

  ASSERT_NE(nullptr, reloaded);
  EXPECT_EQ(
      ConfigSourceType::Default,
      reloaded->inMemoryTreeCacheMinimumItems.getSourceType());
  EXPECT_EQ(absolutePathToThrift(stateDirPath_), source_->getSourcePath());
}

TEST_F(DynamicConfigSourceTest, reloadReadsAChangeOfTheEtcEdenFile) {
  writeEtcEdenFile({.readStateDir = false});
  auto config = makeConfig();
  expectEtcEdenFile(*config);

  writeEtcEdenFile({.readStateDir = false, .items = kNewEtcEdenItems});
  auto reloaded = config->maybeReload();

  ASSERT_NE(nullptr, reloaded);
  EXPECT_EQ(
      kNewEtcEdenItems, reloaded->inMemoryTreeCacheMinimumItems.getValue());
  EXPECT_EQ(absolutePathToThrift(etcEdenPath_), source_->getSourcePath());
  EXPECT_EQ(nullptr, reloaded->maybeReload());
}

TEST_F(DynamicConfigSourceTest, etcEdenChangeWithTheSameChoiceGivesNoReload) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  expectStateDirFile(*config);

  writeEtcEdenFile({.items = kNewEtcEdenItems});

  EXPECT_EQ(nullptr, config->maybeReload());
  EXPECT_EQ(absolutePathToThrift(stateDirPath_), source_->getSourcePath());
}

// migration only, will be removed after cutoff
TEST_F(DynamicConfigSourceTest, writerFollowsEveryProbeTransition) {
  const auto settings = [](unsigned bits) {
    return EtcEdenSettings{
        .readStateDir = bool(bits & 4),
        .enableConfigManager = bool(bits & 2),
        .dryRun = bool(bits & 1)};
  };
  for (unsigned before = 0; before < 8; ++before) {
    for (unsigned after = 0; after < 8; ++after) {
      for (bool stateFirst : {false, true}) {
        SCOPED_TRACE(
            fmt::format(
                "{} -> {}, state first: {}", before, after, stateFirst));
        writeEtcEdenFile(settings(before));
        writeStateDirFile();
        auto config = makeConfig();
        auto check = [&](EtcEdenSettings expected) {
          if (auto next = config->maybeReload()) {
            config = std::move(next);
          }
          auto probe = config->getConfigManagerProbe();
          ASSERT_NE(nullptr, probe);
          EXPECT_EQ(
              expected.enableConfigManager,
              probe->enableConfigManager.getValue());
          EXPECT_EQ(expected.dryRun, probe->configManagerDryRun.getValue());
          EXPECT_EQ(
              expected.readStateDir, probe->edenConfigReadStateDir.getValue());
          if (expected.readStateDir && expected.enableConfigManager &&
              !expected.dryRun) {
            expectStateDirFile(*config);
          } else {
            expectEtcEdenFile(*config);
          }
        };
        check(settings(before));
        for (bool updateState : {stateFirst, !stateFirst}) {
          if (updateState) {
            writeFile(
                stateDirPath_,
                folly::StringPiece{fmt::format(
                    "[config]\nenable-config-manager = {}\nconfig-manager-dry-run = {}\n"
                    "[treecache]\nminimum-items = \"{}\"\n",
                    !settings(after).enableConfigManager,
                    !settings(after).dryRun,
                    kStateDirItems)})
                .value();
          } else {
            const std::filesystem::path etcFile{etcEdenPath_.value()};
            const auto beforeMtime = std::filesystem::last_write_time(etcFile);
            writeEtcEdenFile(settings(after));
            // Windows reload checks use whole seconds.
            std::filesystem::last_write_time(
                etcFile, beforeMtime + std::chrono::seconds{2});
          }
          check(settings(updateState && stateFirst ? before : after));
        }
        config = makeConfig();
        check(settings(after));
      }
    }
  }
}

TEST_F(DynamicConfigSourceTest, writerFollowsUserOverridesAndEtcDeletion) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  const auto original = config->getConfigManagerProbe();
  ASSERT_NE(nullptr, original);
  writeFile(
      userConfigPath_,
      folly::StringPiece{"[config]\nconfig-manager-dry-run = true\n"})
      .value();
  auto next = config->maybeReload();
  ASSERT_NE(nullptr, next);
  expectEtcEdenFile(*next);
  EXPECT_TRUE(next->getConfigManagerProbe()->configManagerDryRun.getValue());
  EXPECT_FALSE(original->configManagerDryRun.getValue());
  const auto data = next->toThriftConfigData();
  EXPECT_EQ(
      absolutePathToThrift(userConfigPath_),
      *data.values()->at("config:config-manager-dry-run").sourcePath());
  ASSERT_EQ(0, std::remove(userConfigPath_.c_str()));
  config = next->maybeReload();
  ASSERT_NE(nullptr, config);
  expectStateDirFile(*config);
  ASSERT_EQ(0, std::remove(etcEdenPath_.c_str()));
  next = config->maybeReload();
  ASSERT_NE(nullptr, next);
  EXPECT_FALSE(next->getConfigManagerProbe()->enableConfigManager.getValue());
  writeEtcEdenFile({});
  config = next->maybeReload();
  ASSERT_NE(nullptr, config);
  expectStateDirFile(*config);
  EXPECT_TRUE(config->getConfigManagerProbe()->enableConfigManager.getValue());
}

TEST_F(DynamicConfigSourceTest, probeUpdatesWithoutReplacingTheReader) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  auto previous = config->getConfigManagerProbe();
  ASSERT_NE(nullptr, previous);
  writeFile(
      etcEdenPath_,
      folly::StringPiece{
          "[config]\nedenconfig-read-state-dir = true\nenable-config-manager = true\n"
          "config-manager-dry-run = false\nconfig-manager-interval = \"2s\"\n"
          "config-manager-local-cfgr-root = \"new-root\"\n"})
      .value();
  EXPECT_EQ(nullptr, config->maybeReload());
  auto current = config->getConfigManagerProbe();
  ASSERT_NE(nullptr, current);
  EXPECT_NE(previous, current);
  EXPECT_EQ(std::chrono::seconds(2), current->configManagerInterval.getValue());
  EXPECT_EQ("new-root", current->configManagerLocalCfgrRoot.getValue());
  EXPECT_TRUE(previous->configManagerLocalCfgrRoot.getValue().empty());
  expectStateDirFile(*config);
}

TEST_F(DynamicConfigSourceTest, fixedSourceHasNoProbe) {
  EXPECT_EQ(
      nullptr, EdenConfig::createTestEdenConfig()->getConfigManagerProbe());
}

TEST_F(DynamicConfigSourceTest, keepsTheStateDirFileThatDoesNotParse) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();
  expectStateDirFile(*config);

  writeFile(stateDirPath_, folly::StringPiece{"[treecache\n"}).value();
  auto broken = config->maybeReload();

  ASSERT_NE(nullptr, broken);
  EXPECT_EQ(
      ConfigSourceType::Default,
      broken->inMemoryTreeCacheMinimumItems.getSourceType());
  EXPECT_EQ(absolutePathToThrift(stateDirPath_), source_->getSourcePath());
  EXPECT_EQ(nullptr, broken->maybeReload());

  writeStateDirFile();
  auto repaired = broken->maybeReload();
  ASSERT_NE(nullptr, repaired);
  expectStateDirFile(*repaired);
}

TEST_F(DynamicConfigSourceTest, logsThePathWhenTheSelectedFileChanges) {
  LogCapture log;
  writeEtcEdenFile({});
  writeStateDirFile();
  auto config = makeConfig();

  writeFile(stateDirPath_, folly::StringPiece{"[treecache]\n"}).value();
  config = config->maybeReload();
  ASSERT_NE(nullptr, config);

  writeEtcEdenFile({.readStateDir = false});
  config = config->maybeReload();
  ASSERT_NE(nullptr, config);

  writeEtcEdenFile({});
  ASSERT_NE(nullptr, config->maybeReload());

  EXPECT_EQ(
      (std::vector<std::string>{
          absolutePathToThrift(etcEdenPath_),
          absolutePathToThrift(stateDirPath_)}),
      log.selectedPaths());
}

TEST_F(DynamicConfigSourceTest, logsNoPathWhenBothFilesHaveTheSamePath) {
  LogCapture log;
  etcEdenPath_ = stateDirPath_;
  writeEtcEdenFile({.readStateDir = false});
  auto config = makeConfig();
  expectEtcEdenFile(*config);

  // The file size must change. On Windows, two fast writes can have the same
  // mtime.
  writeEtcEdenFile({.items = kStateDirItems});
  auto reloaded = config->maybeReload();

  ASSERT_NE(nullptr, reloaded);
  expectStateDirFile(*reloaded);
  EXPECT_EQ(std::vector<std::string>{}, log.selectedPaths());
}

TEST_F(DynamicConfigSourceTest, concurrentReloadKeepsBothUpdates) {
  const auto system = etcEdenDir_ + "edenfs.rc"_pc;
  const auto setSwitch = [&](bool enabled) {
    writeFile(
        system,
        folly::StringPiece{fmt::format(
            "[config]\nedenconfig-read-state-dir = {}\n"
            "enable-config-manager = true\nconfig-manager-dry-run = false\n",
            enabled)})
        .value();
  };
  setSwitch(true);
  writeFile(
      etcEdenPath_, folly::StringPiece{"[treecache]\nminimum-items = \"32\"\n"})
      .value();
  writeStateDirFile();
  auto config = std::make_shared<EdenConfig>(*makeConfig());
  auto sys = std::make_shared<PausingSystemSource>(system);
  config->replaceSource(sys);
  ReloadableConfig current{config};
  expectStateDirFile(*current.getEdenConfig());

  setSwitch(false);
  sys->onNextRead = &current;
  current.maybeReload();
  ASSERT_TRUE(sys->second.valid());
  sys->second.get();
  const auto snapshot = current.getEdenConfig();
  EXPECT_FALSE(snapshot->edenConfigReadStateDir.getValue());
  EXPECT_EQ(absolutePathToThrift(etcEdenPath_), source_->getSourcePath());
  EXPECT_EQ(kEtcEdenItems, snapshot->inMemoryTreeCacheMinimumItems.getValue());
  current.maybeReload();
  EXPECT_EQ(snapshot.get(), current.getEdenConfig().get());
}

TEST_F(DynamicConfigSourceTest, oldSnapshotKeepsTheDynamicPath) {
  writeEtcEdenFile({});
  writeStateDirFile();
  auto old = makeConfig();
  const auto check =
      [](const EdenConfig& config, size_t expected, const AbsolutePath& path) {
        const auto data = config.toThriftConfigData();
        const auto& item = data.values()->at("treecache:minimum-items");
        EXPECT_EQ(std::to_string(expected), *item.parsedValue());
        EXPECT_EQ(absolutePathToThrift(path), *item.sourcePath());
      };
  check(*old, kStateDirItems, stateDirPath_);

  writeEtcEdenFile({.readStateDir = false});
  auto next = old->maybeReload();
  ASSERT_NE(nullptr, next);
  check(*old, kStateDirItems, stateDirPath_);
  check(*next, kEtcEdenItems, etcEdenPath_);
  check(EdenConfig{*next}, kEtcEdenItems, etcEdenPath_);
}
