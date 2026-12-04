/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <atomic>
#include <optional>
#include <string>
#include <unordered_map>

#include "eden/fs/store/ObjectFetchContext.h"

namespace facebook::eden {

struct FetchStatistics {
  struct Access {
    /**
     * Total number of object accesses, including cache hits.
     */
    uint64_t accessCount = 0;

    /**
     * Number of object fetches from the backing store.
     */
    uint64_t fetchCount = 0;

    /**
     * In range [0, 100]. unsigned char is big enough, but prints as a
     * character.
     */
    unsigned short cacheHitRate = 0;

    uint64_t totalBytes = 0;
  };

  Access tree;
  Access blob;
  Access blobMetadata;
};

class StatsFetchContext : public ObjectFetchContext {
 public:
  StatsFetchContext() = default;
  StatsFetchContext(
      OptionalProcessId pid,
      Cause cause,
      CauseDetail causeDetail,
      const std::unordered_map<std::string, std::string>* requestInfo);
  StatsFetchContext(const StatsFetchContext& other);

  // TODO: When ObjectFetchContext is passed by refcounted pointer, make this
  // non-moveable.
  StatsFetchContext(StatsFetchContext&& other) noexcept;
  StatsFetchContext& operator=(StatsFetchContext&&) noexcept;

  void didFetch(
      ObjectType type,
      const ObjectId& id,
      Origin origin,
      uint64_t bytes = 0) override;

  void
  didFetchBatch(ObjectType type, Origin origin, uint64_t count, uint64_t bytes);

  void didFetchFailed(ObjectType type, uint64_t count);
  uint64_t getFailureCount(ObjectType type) const;

  bool shouldCollectStats() const override {
    return true;
  }

  OptionalProcessId getClientPid() const override;

  Cause getCause() const override;

  std::optional<std::string_view> getCauseDetail() const override;

  uint64_t countFetchesOfType(ObjectType type) const;
  uint64_t countFetchesOfTypeAndOrigin(ObjectType type, Origin origin) const;
  uint64_t countBytesFetchedOfTypeAndOrigin(ObjectType type, Origin origin)
      const;

  FetchStatistics computeStatistics() const;

  /**
   * Sums the counts from another fetch context into this one.
   */
  void merge(const StatsFetchContext& other);

  void addPrefetchedBlobSize(uint64_t bytes) override {
    prefetchedBlobBytes_.fetch_add(bytes, std::memory_order_relaxed);
  }

  uint64_t getPrefetchedBlobBytes() const {
    return prefetchedBlobBytes_.load(std::memory_order_relaxed);
  }

  const std::unordered_map<std::string, std::string>* getRequestInfo()
      const override {
    return &requestInfo_;
  }

 private:
  std::atomic<uint64_t> counts_[ObjectFetchContext::kObjectTypeEnumMax]
                               [ObjectFetchContext::kOriginEnumMax] = {};
  std::atomic<uint64_t> bytes_[ObjectFetchContext::kObjectTypeEnumMax]
                              [ObjectFetchContext::kOriginEnumMax] = {};
  std::atomic<uint64_t> failures_[ObjectFetchContext::kObjectTypeEnumMax] = {};
  std::atomic<uint64_t> prefetchedBlobBytes_{0};
  OptionalProcessId clientPid_;
  Cause cause_ = Cause::Unknown;
  CauseDetail causeDetail_;
  std::unordered_map<std::string, std::string> requestInfo_;
};

using StatsFetchContextPtr = RefPtr<StatsFetchContext>;

} // namespace facebook::eden
