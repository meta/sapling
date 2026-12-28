/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/Synchronized.h>

#include <memory>

#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/config/ConfigSource.h"
#include "eden/fs/config/ConfigVariables.h"
#include "eden/fs/config/TomlFileConfigSource.h"

namespace facebook::eden {

class EdenConfig;

/**
 * A `Dynamic` config source that reads one of two TOML files:
 * - The state-directory file, when all of these are true:
 *   - The etc config sets `config:edenconfig-read-state-dir` to true.
 *   - The etc config is in config manager write mode.
 *   - The state-directory file exists.
 * - Else, the etc eden file.
 *
 * The etc config is a probe `EdenConfig`. It reads the system config, the
 * etc eden file as its dynamic config, and the user config.
 *
 * The source makes the choice again at each `shouldReload()` and each
 * `reload()`. A change of the choice is a change of the source.
 */
class DynamicConfigSource final : public ConfigSource {
 public:
  struct Paths {
    AbsolutePath systemConfig;
    AbsolutePath etcEdenDynamicConfig;
    AbsolutePath userConfig;
    AbsolutePath stateDirDynamicConfig;
  };

  /**
   * `substitutions`, `userHomePath` and `systemConfigDir` are the arguments
   * of the probe `EdenConfig`.
   */
  DynamicConfigSource(
      ConfigVariables substitutions,
      AbsolutePathPiece userHomePath,
      AbsolutePathPiece systemConfigDir,
      const Paths& paths);

  ConfigSourceType getSourceType() override {
    return ConfigSourceType::Dynamic;
  }

  /**
   * Returns the path of the file that the last `reload()` read. Before the
   * first `reload()`, returns the path of the etc eden file.
   */
  std::string getSourcePath() override;

  // migration only, will be removed after cutoff
  /** Returns the latest system, etc and user config snapshot. */
  std::shared_ptr<const EdenConfig> getProbe() const {
    return state_.rlock()->probe;
  }

  FileChangeReason shouldReload() override;

  void reload(const ConfigVariables& substitutions, ConfigSettingMap& map)
      override;

 private:
  enum class Choice { EtcEden, StateDir };

  struct State {
    std::shared_ptr<const EdenConfig> probe;
    Choice choice{Choice::EtcEden};
    bool hasReloaded{false};
    TomlFileConfigSource etcEdenSource;
    TomlFileConfigSource stateDirSource;

    TomlFileConfigSource& sourceFor(Choice c) {
      return c == Choice::StateDir ? stateDirSource : etcEdenSource;
    }
  };

  /** Updates the probe, then returns the file that the source must read. */
  Choice chooseFile(State& state) const;

  AbsolutePath etcEdenPath_;
  AbsolutePath stateDirPath_;
  // Two threads can call `EdenConfig::maybeReload()` on configs that share
  // this source.
  folly::Synchronized<State> state_;
};

} // namespace facebook::eden
