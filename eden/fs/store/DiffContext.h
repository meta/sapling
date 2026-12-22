/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/CancellationToken.h>
#include <folly/Range.h>
#include <string>
#include <vector>

#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/store/StatsFetchContext.h"
#include "eden/fs/utils/GlobMatcher.h"
#include "eden/fs/utils/MiniTracer.h"

namespace facebook::eden {

template <typename T>
class ImmediateFuture;
class DiffCallback;
class GitIgnoreStack;
class ObjectStore;
class UserInfo;
class TopLevelIgnores;
class EdenMount;

/**
 * A helper class to store parameters for a TreeInode::diff() operation.
 *
 * These parameters remain fixed across all subdirectories being diffed.
 * Primarily intent is to compound related diff attributes.
 *
 * The DiffContext must be alive for the duration of the async operation it is
 * used in.
 */
class DiffContext {
 public:
  DiffContext(
      DiffCallback* cb,
      folly::CancellationToken cancellation,
      const ObjectFetchContextPtr& fetchContext,
      bool listIgnored,
      CaseSensitivity caseSensitive,
      std::shared_ptr<ObjectStore> os,
      std::unique_ptr<TopLevelIgnores> topLevelIgnores,
      bool throwOnCancel = false,
      GlobMatchOptions globMatchOptions = {});

  DiffContext(const DiffContext&) = delete;
  DiffContext& operator=(const DiffContext&) = delete;
  DiffContext(DiffContext&&) = delete;
  DiffContext& operator=(DiffContext&&) = delete;
  ~DiffContext();

  DiffCallback* const callback;
  std::shared_ptr<ObjectStore> store;
  /**
   * If listIgnored is true information about ignored files will be reported.
   * If listIgnored is false then ignoredFile() will never be called on the
   * callback.  The diff operation may be faster with listIgnored=false, since
   * it can completely omit processing ignored subdirectories.
   */
  bool const listIgnored;

  // Width of the executor running this revision diff (Thrift or diff pool).
  size_t revisionDiffWorkerCount{1};

  // File filters for revision diffs. They never prune directories.
  std::vector<std::string> includedSuffixes;
  std::vector<std::string> excludedSuffixes;

  const GitIgnoreStack* getToplevelIgnore() const;
  bool isCancelled() const;

  /**
   * Throws if the operation has been canceled and throwOnCancel is enabled.
   */
  void throwIfCanceled() const;

  const StatsFetchContext& getStatsContext() {
    return *statsContext_;
  }

  const ObjectFetchContextPtr& getFetchContext() {
    return fetchContext_;
  }

  /** Whether this repository is mounted in case-sensitive mode */
  CaseSensitivity getCaseSensitive() const {
    return caseSensitive_;
  }

  const GlobMatchOptions& getGlobMatchOptions() const {
    return globMatchOptions_;
  }

  /**
   * Create a span for timing instrumentation if a time tracer is set.
   * Returns nullopt if no time tracer is set.
   */
  template <typename... Args>
  std::optional<MiniTracer::Span> createSpan(Args&&... args) {
    return fetchContext_->createSpan(std::forward<Args>(args)...);
  }

 private:
  std::unique_ptr<TopLevelIgnores> topLevelIgnores_;
  const folly::CancellationToken cancellation_;

  StatsFetchContextPtr statsContext_;

  // This redundant, upcasted RefPtr exists to avoid needing to bump the
  // reference count on every fetch.
  ObjectFetchContextPtr fetchContext_;

  // Controls the case sensitivity of the diff operation.
  CaseSensitivity caseSensitive_;

  // Whether to throw an exception when the operation is canceled.
  bool throwOnCancel_;

  GlobMatchOptions globMatchOptions_;
};

} // namespace facebook::eden
