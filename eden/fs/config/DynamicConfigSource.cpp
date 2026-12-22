/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/config/DynamicConfigSource.h"

#include <folly/String.h>
#include <folly/logging/xlog.h>

#include "eden/fs/config/EdenConfig.h"

namespace facebook::eden {

namespace {

/**
 * Returns true if a file exists at `path`. Writes a `WARN` line when `stat`
 * fails with an error other than ENOENT.
 */
bool fileExists(const AbsolutePath& path) {
  auto stat = getFileStat(path.c_str());
  if (stat.hasError() && stat.error() != ENOENT) {
    XLOGF(
        WARN,
        "error accessing config file {}: {}",
        path,
        folly::errnoStr(stat.error()));
  }
  return stat.hasValue();
}

std::shared_ptr<const EdenConfig> makeProbe(
    ConfigVariables substitutions,
    AbsolutePathPiece userHomePath,
    AbsolutePathPiece systemConfigDir,
    const DynamicConfigSource::Paths& paths) {
  return std::make_shared<const EdenConfig>(
      std::move(substitutions),
      userHomePath,
      systemConfigDir,
      EdenConfig::SourceVector{
          std::make_shared<TomlFileConfigSource>(
              paths.systemConfig, ConfigSourceType::SystemConfig),
          std::make_shared<TomlFileConfigSource>(
              paths.etcEdenDynamicConfig, ConfigSourceType::Dynamic),
          std::make_shared<TomlFileConfigSource>(
              paths.userConfig, ConfigSourceType::UserConfig)});
}

} // namespace

DynamicConfigSource::DynamicConfigSource(
    ConfigVariables substitutions,
    AbsolutePathPiece userHomePath,
    AbsolutePathPiece systemConfigDir,
    const Paths& paths)
    : etcEdenPath_{paths.etcEdenDynamicConfig},
      stateDirPath_{paths.stateDirDynamicConfig},
      state_{State{
          .probe = makeProbe(
              std::move(substitutions),
              userHomePath,
              systemConfigDir,
              paths),
          .etcEdenSource =
              TomlFileConfigSource{
                  paths.etcEdenDynamicConfig,
                  ConfigSourceType::Dynamic},
          .stateDirSource = TomlFileConfigSource{
              paths.stateDirDynamicConfig,
              ConfigSourceType::Dynamic}}} {}

std::string DynamicConfigSource::getSourcePath() {
  return absolutePathToThrift(
      state_.rlock()->choice == Choice::StateDir ? stateDirPath_
                                                 : etcEdenPath_);
}

FileChangeReason DynamicConfigSource::shouldReload() {
  auto state = state_.wlock();
  const auto choice = chooseFile(*state);
  if (choice != state->choice) {
    // The source now reads another file, so report a change of the inode.
    return FileChangeReason::INO;
  }
  return state->sourceFor(choice).shouldReload();
}

void DynamicConfigSource::reload(
    const ConfigVariables& substitutions,
    ConfigSettingMap& map) {
  auto state = state_.wlock();
  const auto choice = chooseFile(*state);
  auto& source = state->sourceFor(choice);
  // Both choices can have the same path.
  if (state->hasReloaded && choice != state->choice &&
      etcEdenPath_ != stateDirPath_) {
    XLOGF(INFO, "Selected dynamic config file: {}", source.getSourcePath());
  }
  state->choice = choice;
  state->hasReloaded = true;
  source.reload(substitutions, map);
}

DynamicConfigSource::Choice DynamicConfigSource::chooseFile(
    State& state) const {
  if (auto next = state.probe->maybeReload()) {
    state.probe = std::move(next);
  }
  const auto& probe = *state.probe;
  const bool writeMode = probe.enableConfigManager.getValue() &&
      !probe.configManagerDryRun.getValue();
  if (probe.edenConfigReadStateDir.getValue() && writeMode &&
      fileExists(stateDirPath_)) {
    return Choice::StateDir;
  }
  return Choice::EtcEden;
}

} // namespace facebook::eden
