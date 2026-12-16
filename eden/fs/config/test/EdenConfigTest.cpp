/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/config/EdenConfig.h"

#include <boost/algorithm/string/replace.hpp>
#include <folly/Range.h>
#include <folly/ScopeGuard.h>
#include <folly/logging/LoggerDB.h>
#include <folly/logging/testing/TestLogHandler.h>
#include <folly/testing/TestUtil.h>
#include <folly/testing/TestUtils.h>
#include <gtest/gtest.h>
#include <chrono>
#include <optional>

#include "eden/common/utils/Bug.h"
#include "eden/common/utils/FileUtils.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/config/ConfigSource.h"
#include "eden/fs/config/MinVersionGate.h"
#include "eden/fs/config/TomlFileConfigSource.h"

using folly::test::TemporaryDirectory;
using namespace facebook::eden;
using namespace facebook::eden::path_literals;

namespace {

class EdenConfigTest : public ::testing::Test {
 protected:
  // Top level directory to hold test artifacts
  std::unique_ptr<TemporaryDirectory> rootTestTempDir_;
  AbsolutePath rootTestDir_;

  // Default paths for when the path does not have to exist
  std::string testUser_{"bob"};
  AbsolutePath testHomeDir_;
  AbsolutePath systemConfigDir_;
  AbsolutePath defaultUserConfigPath_;
  AbsolutePath defaultDynamicConfigPath_;
  AbsolutePath defaultSystemConfigPath_;

  // Used by various tests to verify default values is set
  AbsolutePath defaultUserIgnoreFilePath_;
  AbsolutePath defaultSystemIgnoreFilePath_;
  AbsolutePath defaultEdenDirPath_;
  RelativePath clientCertificatePath_{"home/bob/client.pem"};
  bool defaultUseCustomPermissionChecking_ = true;
  size_t defaultTreeCacheMinimumItems_ = 16;

  // Map of test names to system, dynamic, user path
  std::map<std::string, std::tuple<AbsolutePath, AbsolutePath, AbsolutePath>>
      testPathMap_;
  std::string simpleOverRideTest_{"simpleOverRideTest"};

  void SetUp() override {
    testHomeDir_ = canonicalPath("/home") + PathComponentPiece{testUser_};
    systemConfigDir_ = canonicalPath("/etc/eden");
    defaultUserConfigPath_ = testHomeDir_ + ".edenrc"_pc;
    defaultSystemConfigPath_ = systemConfigDir_ + "edenfs.rc"_pc;
    defaultDynamicConfigPath_ = systemConfigDir_ + "edenfs_dynamic.rc"_pc;

    defaultUserIgnoreFilePath_ = testHomeDir_ + ".edenignore"_pc;
    defaultSystemIgnoreFilePath_ = systemConfigDir_ + "ignore"_pc;
    defaultEdenDirPath_ = testHomeDir_ + ".eden"_pc;

    rootTestTempDir_ =
        std::make_unique<TemporaryDirectory>("eden_sys_user_config_test_");
    rootTestDir_ = canonicalPath(rootTestTempDir_->path().string());
    setupSimpleOverRideTest();
  }

  void TearDown() override {
    rootTestTempDir_.reset();
  }

  void setupSimpleOverRideTest() {
    // we need to create the config path, since our getConfig will check that
    // the config file exists before returning it.
    auto homePath = rootTestDir_ + "home"_pc;
    ensureDirectoryExists(homePath);
    auto userPath = homePath + "bob"_pc;
    ensureDirectoryExists(userPath);

    auto clientConfigPath = AbsolutePath(rootTestDir_ + clientCertificatePath_);
    writeFile(clientConfigPath, folly::StringPiece{"test"}).value();

    auto testCaseDir = rootTestDir_ + PathComponent(simpleOverRideTest_);
    ensureDirectoryExists(testCaseDir);

    auto userConfigDir = testCaseDir + "client"_pc;
    ensureDirectoryExists(userConfigDir);

    auto userConfigPath = userConfigDir + ".edenrc"_pc;
    auto userConfigFileData = folly::StringPiece{
        "[core]\n"
        "ignoreFile=\"${HOME}/${USER}/userCustomIgnore\"\n"
        "enable-cgroup-file-cache-reclaim=true\n"
        "cgroup-file-cache-target-bytes=\"123456\"\n"
        "cgroup-file-cache-max-reclaim-bytes=\"654321\"\n"
        "cgroup-file-cache-reclaim-interval=\"3s\"\n"
        "[daemon]\n"
        "environment=[\"TEST_NAME=test_value\"]\n"
        "[thrift]\n"
        "prefetch-blob-batch-size=\"123\"\n"
        "use-custom-permission-checking=\"false\""};
    writeFile(userConfigPath, userConfigFileData).value();

    auto systemConfigDir = testCaseDir + "etc-eden"_pc;
    ensureDirectoryExists(systemConfigDir);

    auto dynamicConfigPath = systemConfigDir + "edenfs_dynamic.rc"_pc;
    auto dynamicConfigFileData = folly::StringPiece{
        "[treecache]\n"
        "minimum-items=\"32\""};
    writeFile(dynamicConfigPath, folly::StringPiece{dynamicConfigFileData})
        .value();

    auto systemConfigPath = systemConfigDir + "edenfs.rc"_pc;
    auto systemConfigFileData = fmt::format(
        "[core]\n"
        "ignoreFile='{}'\n"
        "systemIgnoreFile='{}'\n"
        "[thrift]\n"
        "use-custom-permission-checking=true\n"
        "[ssl]\n"
        "client-certificate-locations=['{}']\n",
        folly::kIsWindows ? "\\\\?\\should_be_over_ridden"
                          : "/should_be_over_ridden",
        folly::kIsWindows ? "\\\\?\\etc\\eden\\systemCustomIgnore"
                          : "/etc/eden/systemCustomIgnore",
        clientConfigPath);
    writeFile(systemConfigPath, folly::StringPiece{systemConfigFileData})
        .value();

    testPathMap_[simpleOverRideTest_] =
        std::tuple<AbsolutePath, AbsolutePath, AbsolutePath>(
            systemConfigPath, dynamicConfigPath, userConfigPath);
  }

  AbsolutePath writeConfigFile(PathComponentPiece name, std::string_view data) {
    auto path = rootTestDir_ + name;
    writeFile(path, folly::StringPiece{data}).value();
    return path;
  }

  std::shared_ptr<EdenConfig> makeConfig(EdenConfig::SourceVector sources) {
    return std::make_shared<EdenConfig>(
        getDefaultVariables(),
        testHomeDir_,
        systemConfigDir_,
        std::move(sources));
  }

  ConfigVariables getDefaultVariables() {
    ConfigVariables rv;
    rv["HOME"] = testHomeDir_.c_str();
    rv["USER"] = testUser_;
    rv["USER_ID"] = "0";
    return rv;
  }
};
} // namespace

TEST_F(EdenConfigTest, defaultTest) {
  auto edenConfig = std::make_shared<EdenConfig>(
      ConfigVariables{},
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  // Configuration
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(
      edenConfig->systemIgnoreFile.getValue(), defaultSystemIgnoreFilePath_);
  EXPECT_EQ(edenConfig->edenDir.getValue(), defaultEdenDirPath_);
  EXPECT_EQ(
      edenConfig->thriftUseCustomPermissionChecking.getValue(),
      defaultUseCustomPermissionChecking_);
  EXPECT_EQ(
      edenConfig->inMemoryTreeCacheMinimumItems.getValue(),
      defaultTreeCacheMinimumItems_);
  EXPECT_EQ(
      edenConfig->daemonEnvironment.getValue(), std::vector<std::string>{});
  EXPECT_EQ(edenConfig->prefetchBlobBatchSize.getValue(), 4096);
  EXPECT_TRUE(edenConfig->overlayUseWal.getValue());
  EXPECT_FALSE(edenConfig->enableCgroupFileCacheReclaim.getValue());
  EXPECT_EQ(
      10ULL * 1024 * 1024 * 1024,
      edenConfig->cgroupFileCacheTargetBytes.getValue());
  EXPECT_EQ(
      10ULL * 1024 * 1024 * 1024,
      edenConfig->cgroupFileCacheMaxReclaimBytes.getValue());
  EXPECT_EQ(
      std::chrono::seconds{10},
      edenConfig->cgroupFileCacheReclaimInterval.getValue());
}

TEST_F(EdenConfigTest, simpleSetGetTest) {
  AbsolutePath userConfigPath =
      testHomeDir_ + "differentConfigPath/.edenrc"_relpath;
  AbsolutePath systemConfigPath = canonicalPath("/etc/eden/fix/edenfs.rc");
  AbsolutePath dynamicConfigPath =
      canonicalPath("/etc/eden/fix/edenfs_dynamic.rc");
  AbsolutePath systemConfigDir = canonicalPath("/etc/eden/fix");

  ConfigVariables substitutions;
  substitutions["USER"] = testUser_;

  auto edenConfig = std::make_shared<EdenConfig>(
      std::move(substitutions),
      testHomeDir_,
      systemConfigDir,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              systemConfigPath, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              dynamicConfigPath, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              userConfigPath, ConfigSourceType::UserConfig)});

  AbsolutePath ignoreFile = canonicalPath("/home/bob/alternativeIgnore");
  AbsolutePath systemIgnoreFile = canonicalPath("/etc/eden/fix/systemIgnore");
  AbsolutePath edenDir = canonicalPath("/home/bob/alt/.eden");
  AbsolutePath clientCertificate = rootTestDir_ + clientCertificatePath_;
  bool useCustomPermissionChecking = false;
  size_t treeCacheMinimumItems = 36;

  // Configuration
  edenConfig->userIgnoreFile.setValue(
      ignoreFile, ConfigSourceType::CommandLine);
  edenConfig->systemIgnoreFile.setValue(
      systemIgnoreFile, ConfigSourceType::CommandLine);
  edenConfig->edenDir.setValue(edenDir, ConfigSourceType::CommandLine);
  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate.asString()}, ConfigSourceType::CommandLine);
  edenConfig->thriftUseCustomPermissionChecking.setValue(
      useCustomPermissionChecking, ConfigSourceType::CommandLine);
  edenConfig->inMemoryTreeCacheMinimumItems.setValue(
      treeCacheMinimumItems, ConfigSourceType::CommandLine);

  // Configuration
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), ignoreFile);
  EXPECT_EQ(edenConfig->systemIgnoreFile.getValue(), systemIgnoreFile);
  EXPECT_EQ(edenConfig->edenDir.getValue(), edenDir);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate.asString()));
  EXPECT_EQ(
      edenConfig->thriftUseCustomPermissionChecking.getValue(),
      useCustomPermissionChecking);
  EXPECT_EQ(
      edenConfig->inMemoryTreeCacheMinimumItems.getValue(),
      treeCacheMinimumItems);
}

TEST_F(EdenConfigTest, cloneTest) {
  AbsolutePath ignoreFile = canonicalPath("/NON_DEFAULT_IGNORE_FILE");
  AbsolutePath systemIgnoreFile =
      canonicalPath("/NON_DEFAULT_SYSTEM_IGNORE_FILE");
  AbsolutePath edenDir = canonicalPath("/NON_DEFAULT_EDEN_DIR");
  AbsolutePath clientCertificate =
      rootTestDir_ + PathComponent{"NON_DEFAULT_CLIENT_CERTIFICATE"};
  writeFile(clientCertificate, folly::StringPiece{"test"}).value();
  bool useCustomPermissionChecking = false;
  size_t treeCacheMinimumItems = 36;

  ConfigVariables substitutions;
  substitutions["USER"] = testUser_;

  std::shared_ptr<EdenConfig> configCopy;
  {
    auto edenConfig = std::make_shared<EdenConfig>(
        std::move(substitutions),
        testHomeDir_,
        systemConfigDir_,
        EdenConfig::SourceVector{
            std::make_shared<TomlFileConfigSource>(
                defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
            std::make_shared<TomlFileConfigSource>(
                defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
            std::make_shared<TomlFileConfigSource>(
                defaultUserConfigPath_, ConfigSourceType::UserConfig)});

    // Configuration
    edenConfig->userIgnoreFile.setValue(
        ignoreFile, ConfigSourceType::CommandLine);
    edenConfig->systemIgnoreFile.setValue(
        systemIgnoreFile, ConfigSourceType::SystemConfig);
    edenConfig->edenDir.setValue(edenDir, ConfigSourceType::UserConfig);
    edenConfig->clientCertificateLocations.setValue(
        {clientCertificate.asString()}, ConfigSourceType::UserConfig);
    edenConfig->thriftUseCustomPermissionChecking.setValue(
        useCustomPermissionChecking, ConfigSourceType::UserConfig);
    edenConfig->inMemoryTreeCacheMinimumItems.setValue(
        treeCacheMinimumItems, ConfigSourceType::CommandLine);

    EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), ignoreFile);
    EXPECT_EQ(edenConfig->systemIgnoreFile.getValue(), systemIgnoreFile);
    EXPECT_EQ(edenConfig->edenDir.getValue(), edenDir);
    EXPECT_EQ(
        edenConfig->getClientCertificate(),
        normalizeBestEffort(clientCertificate.asString()));
    EXPECT_EQ(
        edenConfig->thriftUseCustomPermissionChecking.getValue(),
        useCustomPermissionChecking);
    EXPECT_EQ(
        edenConfig->inMemoryTreeCacheMinimumItems.getValue(),
        treeCacheMinimumItems);

    configCopy = std::make_shared<EdenConfig>(*edenConfig);
  }

  EXPECT_EQ(configCopy->userIgnoreFile.getValue(), ignoreFile);
  EXPECT_EQ(configCopy->systemIgnoreFile.getValue(), systemIgnoreFile);
  EXPECT_EQ(configCopy->edenDir.getValue(), edenDir);
  EXPECT_EQ(
      configCopy->getClientCertificate(),
      normalizeBestEffort(clientCertificate.asString()));
  EXPECT_EQ(
      configCopy->thriftUseCustomPermissionChecking.getValue(),
      useCustomPermissionChecking);
  EXPECT_EQ(
      configCopy->inMemoryTreeCacheMinimumItems.getValue(),
      treeCacheMinimumItems);

  configCopy->clearAll(ConfigSourceType::UserConfig);
  configCopy->clearAll(ConfigSourceType::Dynamic);
  configCopy->clearAll(ConfigSourceType::SystemConfig);
  configCopy->clearAll(ConfigSourceType::CommandLine);

  EXPECT_EQ(configCopy->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(
      configCopy->systemIgnoreFile.getValue(), defaultSystemIgnoreFilePath_);
  EXPECT_EQ(configCopy->edenDir.getValue(), defaultEdenDirPath_);
  EXPECT_EQ(
      configCopy->thriftUseCustomPermissionChecking.getValue(),
      defaultUseCustomPermissionChecking_);
  EXPECT_EQ(
      configCopy->inMemoryTreeCacheMinimumItems.getValue(),
      defaultTreeCacheMinimumItems_);
}

TEST_F(EdenConfigTest, clearAllTest) {
  auto edenConfig = std::make_shared<EdenConfig>(
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  AbsolutePath fromUserConfigPath =
      defaultUserConfigPath_ + "FROM_USER_CONFIG"_pc;
  AbsolutePath fromSystemConfigPath =
      systemConfigDir_ + "FROM_SYSTEM_CONFIG"_pc;
  AbsolutePath fromCommandLine =
      defaultUserConfigPath_ + "alt/FROM_COMMAND_LINE"_relpath;

  // We will set the config on 3 properties, each with different sources
  // We will then run for each source to check results
  edenConfig->userIgnoreFile.setValue(
      fromUserConfigPath, ConfigSourceType::UserConfig);
  edenConfig->systemIgnoreFile.setValue(
      fromSystemConfigPath, ConfigSourceType::SystemConfig);
  edenConfig->edenDir.setValue(fromCommandLine, ConfigSourceType::CommandLine);
  edenConfig->edenDir.setValue(
      fromUserConfigPath, ConfigSourceType::UserConfig);
  edenConfig->edenDir.setValue(
      fromSystemConfigPath, ConfigSourceType::SystemConfig);

  // Check over-rides
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), fromUserConfigPath);
  EXPECT_EQ(edenConfig->systemIgnoreFile.getValue(), fromSystemConfigPath);
  EXPECT_EQ(edenConfig->edenDir.getValue(), fromCommandLine);

  // Clear UserConfig and check
  edenConfig->clearAll(ConfigSourceType::UserConfig);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(edenConfig->systemIgnoreFile.getValue(), fromSystemConfigPath);
  EXPECT_EQ(edenConfig->edenDir.getValue(), fromCommandLine);

  // Clear SystemConfig and check
  edenConfig->clearAll(ConfigSourceType::SystemConfig);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(
      edenConfig->systemIgnoreFile.getValue(), defaultSystemIgnoreFilePath_);
  EXPECT_EQ(edenConfig->edenDir.getValue(), fromCommandLine);

  // Clear CommandLine and check
  edenConfig->clearAll(ConfigSourceType::CommandLine);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(
      edenConfig->systemIgnoreFile.getValue(), defaultSystemIgnoreFilePath_);
  EXPECT_EQ(edenConfig->edenDir.getValue(), defaultEdenDirPath_);
}

TEST_F(EdenConfigTest, overRideNotAllowedTest) {
  auto edenConfig = std::make_shared<EdenConfig>(
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  // Check default (starting point)
  EXPECT_EQ(
      edenConfig->userIgnoreFile.getValue(),
      canonicalPath("/home/bob/.edenignore"));

  // Set from cli and verify that cannot over-ride
  AbsolutePath cliIgnoreFile = canonicalPath("/CLI_IGNORE_FILE");
  AbsolutePath ignoreFile = canonicalPath("/USER_IGNORE_FILE");
  AbsolutePath systemIgnoreFile = canonicalPath("/SYSTEM_IGNORE_FILE");

  edenConfig->userIgnoreFile.setValue(
      cliIgnoreFile, ConfigSourceType::CommandLine);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), cliIgnoreFile);

  edenConfig->userIgnoreFile.setValue(
      cliIgnoreFile, ConfigSourceType::SystemConfig);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), cliIgnoreFile);

  edenConfig->userIgnoreFile.setValue(ignoreFile, ConfigSourceType::UserConfig);
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), cliIgnoreFile);
}

TEST_F(EdenConfigTest, loadSystemDynamicUserConfigTest) {
  auto edenConfig = std::make_shared<EdenConfig>(
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              std::get<0>(testPathMap_[simpleOverRideTest_]),
              ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              std::get<1>(testPathMap_[simpleOverRideTest_]),
              ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              std::get<2>(testPathMap_[simpleOverRideTest_]),
              ConfigSourceType::UserConfig)});

  auto clientConfigPath = rootTestDir_ + clientCertificatePath_;

  EXPECT_EQ(edenConfig->edenDir.getValue(), defaultEdenDirPath_);

  EXPECT_EQ(
      edenConfig->userIgnoreFile.getValue(),
      canonicalPath("/home/bob/bob/userCustomIgnore"));
  EXPECT_EQ(
      edenConfig->systemIgnoreFile.getValue(),
      canonicalPath("/etc/eden/systemCustomIgnore"));
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientConfigPath.view()));
  EXPECT_FALSE(edenConfig->thriftUseCustomPermissionChecking.getValue());
  EXPECT_EQ(edenConfig->inMemoryTreeCacheMinimumItems.getValue(), 32);
  EXPECT_EQ(
      edenConfig->daemonEnvironment.getValue(),
      std::vector<std::string>{"TEST_NAME=test_value"});
  EXPECT_EQ(edenConfig->prefetchBlobBatchSize.getValue(), 123);
  EXPECT_TRUE(edenConfig->enableCgroupFileCacheReclaim.getValue());
  EXPECT_EQ(123456, edenConfig->cgroupFileCacheTargetBytes.getValue());
  EXPECT_EQ(654321, edenConfig->cgroupFileCacheMaxReclaimBytes.getValue());
  EXPECT_EQ(
      std::chrono::seconds{3},
      edenConfig->cgroupFileCacheReclaimInterval.getValue());
}

TEST_F(EdenConfigTest, nonExistingConfigFiles) {
  auto userConfigPath = testHomeDir_ + ".FILE_DOES_NOT_EXIST"_pc;
  auto systemConfigPath = systemConfigDir_ + "FILE_DOES_NOT_EXIST.rc"_pc;
  auto dynamicConfigPath = systemConfigDir_ + "FILE_DOES_NOT_EXIST_cfgr.rc"_pc;

  auto edenConfig = std::make_shared<EdenConfig>(
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              systemConfigPath, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              dynamicConfigPath, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              userConfigPath, ConfigSourceType::UserConfig)});

  // Check default configuration is set
  EXPECT_EQ(edenConfig->userIgnoreFile.getValue(), defaultUserIgnoreFilePath_);
  EXPECT_EQ(
      edenConfig->systemIgnoreFile.getValue(), defaultSystemIgnoreFilePath_);
  EXPECT_EQ(edenConfig->edenDir.getValue(), defaultEdenDirPath_);
  EXPECT_EQ(
      edenConfig->thriftUseCustomPermissionChecking.getValue(),
      defaultUseCustomPermissionChecking_);
  EXPECT_EQ(
      edenConfig->inMemoryTreeCacheMinimumItems.getValue(),
      defaultTreeCacheMinimumItems_);
}

TEST_F(EdenConfigTest, variablesExpandInPathOptions) {
  auto systemConfigDir = rootTestDir_ + "etc-eden"_pc;
  ensureDirectoryExists(systemConfigDir);

  auto userConfigPath = rootTestDir_ + "user-edenrc"_pc;
  auto getConfig = [&]() {
    ConfigVariables substitutions;
    substitutions["HOME"] = canonicalPath("/testhomedir").c_str();
    substitutions["USER"] = "testusername";
    substitutions["USER_ID"] = "42";
    substitutions["THRIFT_TLS_CL_CERT_PATH"] = "edenTest";

    return EdenConfig{
        std::move(substitutions),
        canonicalPath("/testhomedir"),
        systemConfigDir,
        EdenConfig::SourceVector{
            std::make_shared<TomlFileConfigSource>(
                systemConfigDir + "system-edenrc"_pc,
                ConfigSourceType::SystemConfig),
            std::make_shared<TomlFileConfigSource>(
                systemConfigDir + "edenfs_dynamic.rc"_pc,
                ConfigSourceType::Dynamic),
            std::make_shared<TomlFileConfigSource>(
                userConfigPath, ConfigSourceType::UserConfig)}};
  };

  writeFile(
      userConfigPath,
      folly::ByteRange{fmt::format(
          "[core]\n"
          "ignoreFile=\"{}\"\n",
          "${HOME}/myignore")})
      .value();
  EXPECT_EQ(
      getConfig().userIgnoreFile.getValue(),
      canonicalPath("/testhomedir/myignore"));

  writeFile(
      userConfigPath,
      folly::ByteRange{fmt::format(
          "[core]\n"
          "ignoreFile='{}'\n",
          folly::kIsWindows ? "\\\\?\\home\\${USER}\\myignore"
                            : "/home/${USER}/myignore")})
      .value();
  EXPECT_EQ(
      getConfig().userIgnoreFile.getValue(),
      canonicalPath("/home/testusername/myignore"));

  writeFile(
      userConfigPath,
      folly::ByteRange{fmt::format(
          "[core]\n"
          "ignoreFile='{}'\n",
          folly::kIsWindows ? "\\\\?\\var\\user\\${USER_ID}\\myignore"
                            : "/var/user/${USER_ID}/myignore")})
      .throwUnlessValue();
  EXPECT_EQ(
      getConfig().userIgnoreFile.getValue(),
      canonicalPath("/var/user/42/myignore"));

  writeFile(
      userConfigPath,
      folly::ByteRange{fmt::format(
          "[core]\n"
          "ignoreFile='{}'\n",
          folly::kIsWindows
              ? "\\\\?\\var\\user\\${THRIFT_TLS_CL_CERT_PATH}\\myignore"
              : "/var/user/${THRIFT_TLS_CL_CERT_PATH}/myignore")})
      .throwUnlessValue();
  EXPECT_EQ(
      getConfig().userIgnoreFile.getValue(),
      canonicalPath("/var/user/edenTest/myignore"));
}

TEST_F(EdenConfigTest, minVersionGatedEntries) {
  auto systemConfigDir = rootTestDir_ + "etc-eden-gated"_pc;
  ensureDirectoryExists(systemConfigDir);
  auto dynamicConfigPath = systemConfigDir + "edenfs_dynamic.rc"_pc;

  auto loadMinimumItems = [&](std::string_view contents,
                              std::optional<EdenVersion> buildVersion) {
    writeFile(dynamicConfigPath, folly::ByteRange{folly::StringPiece{contents}})
        .value();
    EdenConfig edenConfig{
        getDefaultVariables(),
        testHomeDir_,
        systemConfigDir,
        EdenConfig::SourceVector{std::make_shared<TomlFileConfigSource>(
            dynamicConfigPath, ConfigSourceType::Dynamic, buildVersion)}};
    return edenConfig.inMemoryTreeCacheMinimumItems.getValue();
  };

  constexpr std::string_view kTieredConfig =
      "[treecache]\n"
      "minimum-items = \"32\"\n"
      "\"minimum-items@min-version=20260901\" = \"64\"\n"
      "\"minimum-items@min-version=20270101-120000\" = \"128\"\n";

  // The highest satisfied gate wins over lower gates and the plain entry.
  EXPECT_EQ(loadMinimumItems(kTieredConfig, EdenVersion{20260915, 81814}), 64);
  EXPECT_EQ(
      loadMinimumItems(kTieredConfig, EdenVersion{20270101, 120000}), 128);
  // A gate is inclusive.
  EXPECT_EQ(loadMinimumItems(kTieredConfig, EdenVersion{20260901, 0}), 64);
  // Nothing satisfied leaves the plain entry.
  EXPECT_EQ(loadMinimumItems(kTieredConfig, EdenVersion{20250101, 0}), 32);
  // A dev build is newer than any release.
  EXPECT_EQ(loadMinimumItems(kTieredConfig, std::nullopt), 128);
  // An unparsable build version is reported as 0 and satisfies nothing.
  EXPECT_EQ(loadMinimumItems(kTieredConfig, EdenVersion{}), 32);

  // Without a plain entry an unsatisfied gate falls through to the default.
  EXPECT_EQ(
      loadMinimumItems(
          "[treecache]\n"
          "\"minimum-items@min-version=20270101\" = \"128\"\n",
          EdenVersion{20260915, 0}),
      defaultTreeCacheMinimumItems_);

  // A malformed gate is ignored rather than applied ungated.
  EXPECT_EQ(
      loadMinimumItems(
          "[treecache]\n"
          "minimum-items = \"32\"\n"
          "\"minimum-items@min-version=bogus\" = \"999\"\n",
          std::nullopt),
      32);

  // A gated key for an unknown setting is skipped like any unknown key.
  EXPECT_EQ(
      loadMinimumItems(
          "[treecache]\n"
          "\"no-such-setting@min-version=20200101\" = \"1\"\n"
          "minimum-items = \"32\"\n",
          std::nullopt),
      32);
}

TEST_F(EdenConfigTest, duplicateOdsOwnerOncallFallsBackOnReload) {
  const auto path = rootTestDir_ + "edenfs_dynamic.rc"_pc;
  writeFileAtomic(
      path,
      folly::StringPiece{
          "[telemetry]\nods-owner-groups = ['old:team', 'new:team']\n"})
      .value();
  EdenConfig config{
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{std::make_shared<TomlFileConfigSource>(
          path, ConfigSourceType::Dynamic)}};
  EXPECT_EQ(ConfigSourceType::Dynamic, config.odsOwnerGroups.getSourceType());
  EXPECT_FALSE(config.enableOdsLogging.getValue());
  const auto& groups = config.odsOwnerGroups.getValue();
  EXPECT_EQ("team", groups.at("old"));
  EXPECT_EQ("team", groups.at("new"));

  writeFileAtomic(
      path,
      folly::StringPiece{
          "[telemetry]\nods-owner-groups = ['new:team', 'new:wrong']\n"})
      .value();
  const auto reloaded = config.maybeReload();
  ASSERT_NE(nullptr, reloaded);
  EXPECT_EQ(
      ConfigSourceType::Default, reloaded->odsOwnerGroups.getSourceType());
  EXPECT_TRUE(reloaded->odsOwnerGroups.getValue().empty());
}

TEST_F(EdenConfigTest, listSettingGivenScalarIsIgnored) {
  auto systemConfigDir = rootTestDir_ + "etc-eden-list-scalar"_pc;
  ensureDirectoryExists(systemConfigDir);
  auto dynamicConfigPath = systemConfigDir + "edenfs_dynamic.rc"_pc;
  writeFile(
      dynamicConfigPath,
      folly::StringPiece{"[notify]\n"
                         "vcs-directories = true\n"
                         "[treecache]\n"
                         "minimum-items = \"32\"\n"})
      .value();

  EdenConfig edenConfig{
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir,
      EdenConfig::SourceVector{std::make_shared<TomlFileConfigSource>(
          dynamicConfigPath, ConfigSourceType::Dynamic)}};

  EXPECT_EQ(
      ConfigSourceType::Default, edenConfig.vcsDirectories.getSourceType());
  EXPECT_EQ(32, edenConfig.inMemoryTreeCacheMinimumItems.getValue());
}

TEST_F(EdenConfigTest, missing_config_files_never_change) {
  auto userConfigDir = rootTestDir_ + "user-home"_pc;
  auto userConfigPath = userConfigDir + ".edenrc"_pc;

  TomlFileConfigSource source{userConfigPath, ConfigSourceType::UserConfig};
  EXPECT_EQ(FileChangeReason::NONE, source.shouldReload());
  // shouldReload updates its internal state, so check that it hasn't changed
  // its mind.
  EXPECT_EQ(FileChangeReason::NONE, source.shouldReload());
}

TEST_F(EdenConfigTest, clientCertIsFirstAvailable) {
  // cert1 and cert2 are both be available, so they could be returned from
  // getConfig. However, cert3 is not available, so it can not be.
  AbsolutePath clientCertificate1 = rootTestDir_ + "cert1"_pc;
  writeFile(clientCertificate1, folly::StringPiece{"test"}).value();
  AbsolutePath clientCertificate2 = rootTestDir_ + "cert2"_pc;
  writeFile(clientCertificate2, folly::StringPiece{"test"}).value();
  AbsolutePath clientCertificate3 = rootTestDir_ + "cert3"_pc;

  auto edenConfig = std::make_shared<EdenConfig>(
      ConfigVariables{},
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate1.asString(), clientCertificate2.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate1.asString()));

  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate2.asString(), clientCertificate1.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate2.asString()));

  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate1.asString(), clientCertificate3.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate1.asString()));

  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate3.asString(), clientCertificate1.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate1.asString()));
  edenConfig->clientCertificateLocations.setValue(
      {"${A_NON_EXISTENT_ENV_VAR}", clientCertificate1.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate1.asString()));
}

TEST_F(EdenConfigTest, fallbackToOldSingleCertConfig) {
  // used in list cert
  AbsolutePath clientCertificate1 = rootTestDir_ + "cert1"_pc;
  writeFile(clientCertificate1, folly::StringPiece{"test"}).value();
  AbsolutePath clientCertificate2 = rootTestDir_ + "cert2"_pc;
  writeFile(clientCertificate2, folly::StringPiece{"test"}).value();
  // used in invalid list cert
  AbsolutePath clientCertificate3 = rootTestDir_ + "cert3"_pc;
  // used in single cert
  AbsolutePath clientCertificate4 = rootTestDir_ + "cert4"_pc;

  auto edenConfig = std::make_shared<EdenConfig>(
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  // Without clientCertificateLocations set clientCertificate should be used.
  edenConfig->clientCertificate.setValue(
      clientCertificate4, ConfigSourceType::UserConfig);
  edenConfig->clientCertificateLocations.setValue(
      {}, ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate4.asString()));

  // Now that clientCertificateLocations is set this should be used.
  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate1.asString(), clientCertificate2.asString()},
      ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate1.asString()));

  // Now that clientCertificateLocations does not contain a valid cert we should
  // fall back to the old single cert.
  edenConfig->clientCertificateLocations.setValue(
      {clientCertificate3.asString()}, ConfigSourceType::UserConfig);
  EXPECT_EQ(
      edenConfig->getClientCertificate(),
      normalizeBestEffort(clientCertificate4.asString()));
}

TEST_F(EdenConfigTest, unparsableConfigFileLogsTheParseError) {
  // The XLOG category name comes from the source path, which differs between
  // platforms and build modes, so capture at the root and filter by prefix.
  auto logHandler = std::make_shared<folly::TestLogHandler>();
  auto* rootCategory = folly::LoggerDB::get().getCategory("");
  auto previousHandlers = rootCategory->getHandlers();
  rootCategory->addHandler(logHandler);
  SCOPE_EXIT {
    rootCategory->replaceHandlers(std::move(previousHandlers));
  };

  auto systemConfigDir = rootTestDir_ + "etc-eden-unparsable"_pc;
  ensureDirectoryExists(systemConfigDir);
  auto dynamicConfigPath = systemConfigDir + "edenfs_dynamic.rc"_pc;
  writeFile(dynamicConfigPath, folly::StringPiece{"[]\n"}).value();
  EdenConfig edenConfig{
      getDefaultVariables(),
      testHomeDir_,
      systemConfigDir,
      EdenConfig::SourceVector{std::make_shared<TomlFileConfigSource>(
          dynamicConfigPath, ConfigSourceType::Dynamic)}};

  // Only the path's spelling varies by platform, so match around it.
  auto messages = logHandler->getMessageValues();
  std::vector<std::string> parseFailures;
  for (const auto& message : messages) {
    if (message.starts_with("Failed to parse config file: ")) {
      parseFailures.push_back(message);
    }
  }
  ASSERT_EQ(1, parseFailures.size()) << testing::PrintToString(messages);
  EXPECT_TRUE(
      parseFailures[0].ends_with(
          "edenfs_dynamic.rc. Skipping, error: Table name cannot be empty at line 1"))
      << parseFailures[0];
}

TEST_F(EdenConfigTest, getValueByFullKey) {
  auto edenConfig = std::make_shared<EdenConfig>(
      ConfigVariables{},
      testHomeDir_,
      systemConfigDir_,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              defaultSystemConfigPath_, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              defaultDynamicConfigPath_, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              defaultUserConfigPath_, ConfigSourceType::UserConfig)});

  EXPECT_EQ(
      edenConfig->getValueByFullKey("thrift:use-custom-permission-checking"),
      "true");
  edenConfig->thriftUseCustomPermissionChecking.setValue(
      false, ConfigSourceType::CommandLine);
  EXPECT_EQ(
      edenConfig->getValueByFullKey("thrift:use-custom-permission-checking"),
      "false");

  EXPECT_EQ(
      edenConfig->getValueByFullKey(
          "bad-section:use-custom-permission-checking"),
      std::nullopt);
  EXPECT_EQ(edenConfig->getValueByFullKey("thrift:bad-entry"), std::nullopt);

  EdenBugDisabler noCrash;
  EXPECT_THROW_RE(
      edenConfig->getValueByFullKey("ill-formed-key"),
      std::runtime_error,
      "ill-formed");
}

TEST_F(EdenConfigTest, replaceSourceKeepsThePrecedenceOfTheType) {
  auto edenConfig = makeConfig(
      {std::make_shared<TomlFileConfigSource>(
           writeConfigFile(
               "system.rc"_pc,
               "[treecache]\nminimum-items = \"20\"\n"
               "[thrift]\nprefetch-blob-batch-size = \"1\"\n"),
           ConfigSourceType::SystemConfig),
       std::make_shared<NullConfigSource>(ConfigSourceType::Dynamic),
       std::make_shared<TomlFileConfigSource>(
           writeConfigFile(
               "user.rc"_pc, "[thrift]\nprefetch-blob-batch-size = \"3\"\n"),
           ConfigSourceType::UserConfig)});
  EXPECT_EQ(20, edenConfig->inMemoryTreeCacheMinimumItems.getValue());

  const auto dynamicPath = writeConfigFile(
      "dynamic.rc"_pc,
      "[treecache]\nminimum-items = \"30\"\n"
      "[thrift]\nprefetch-blob-batch-size = \"2\"\n");
  edenConfig->replaceSource(
      std::make_shared<TomlFileConfigSource>(
          dynamicPath, ConfigSourceType::Dynamic));

  EXPECT_EQ(30, edenConfig->inMemoryTreeCacheMinimumItems.getValue());
  EXPECT_EQ(3, edenConfig->prefetchBlobBatchSize.getValue());
  const auto data = edenConfig->toThriftConfigData();
  EXPECT_EQ(
      absolutePathToThrift(dynamicPath),
      *data.values()->at("treecache:minimum-items").sourcePath());
}

TEST_F(EdenConfigTest, replaceSourceRemovesTheValuesOfTheOldSource) {
  auto edenConfig = makeConfig({std::make_shared<TomlFileConfigSource>(
      writeConfigFile("old.rc"_pc, "[treecache]\nminimum-items = \"30\"\n"),
      ConfigSourceType::Dynamic)});
  EXPECT_EQ(30, edenConfig->inMemoryTreeCacheMinimumItems.getValue());

  edenConfig->replaceSource(
      std::make_shared<TomlFileConfigSource>(
          writeConfigFile("new.rc"_pc, "[thrift]\n"),
          ConfigSourceType::Dynamic));

  EXPECT_EQ(
      ConfigSourceType::Default,
      edenConfig->inMemoryTreeCacheMinimumItems.getSourceType());
}

TEST_F(EdenConfigTest, maybeReloadReadsTheReplacedSource) {
  auto edenConfig = makeConfig(
      {std::make_shared<NullConfigSource>(ConfigSourceType::Dynamic)});
  const auto dynamicPath =
      writeConfigFile("dynamic.rc"_pc, "[treecache]\nminimum-items = \"30\"\n");
  edenConfig->replaceSource(
      std::make_shared<TomlFileConfigSource>(
          dynamicPath, ConfigSourceType::Dynamic));

  writeConfigFile("dynamic.rc"_pc, "[treecache]\nminimum-items = \"400\"\n");
  auto reloaded = edenConfig->maybeReload();

  ASSERT_NE(nullptr, reloaded);
  EXPECT_EQ(400, reloaded->inMemoryTreeCacheMinimumItems.getValue());
}
