/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <folly/coro/Task.h>
#include <folly/coro/safe/NowTask.h>
#include <folly/portability/GTestProd.h>

#include "eden/common/utils/PathMap.h"
#include "eden/common/utils/RefPtr.h"
#include "eden/fs/store/BackingStore.h"
#include "eden/fs/store/filter/Filter.h"
#include "eden/fs/store/filter/FilteredObjectId.h"

namespace facebook::eden {

class BackingStore;
class ReloadableConfig;

/**
 * Implementation of a BackingStore that allows filtering sets of paths from
 * the checkout.
 *
 * The FilteredBackingStore filters paths at the tree level, so much of the
 * blob implementation is the same. Filtering is achieved by never creating
 * FilteredObjectIds for paths contained in the filter list.
 */
class FilteredBackingStore
    : public BackingStore,
      public std::enable_shared_from_this<FilteredBackingStore> {
 public:
  FilteredBackingStore(
      std::shared_ptr<BackingStore> backingStore,
      std::unique_ptr<Filter> filter,
      std::shared_ptr<ReloadableConfig> config);

  ~FilteredBackingStore() override;

  ObjectComparison compareObjectsById(const ObjectId& one, const ObjectId& two)
      override;

  ObjectComparison compareRootsById(const RootId& one, const RootId& two)
      override;

  void periodicManagementTask() override;

  void startRecordingFetch() override;

  std::unordered_set<std::string> stopRecordingFetch() override;

  ImmediateFuture<folly::Unit> importManifestForRoot(
      const RootId& rootId,
      const Hash20& manifest,
      const ObjectFetchContextPtr& context) override;

  folly::coro::now_task<folly::Unit> co_importManifestForRoot(
      const RootId& rootId,
      const Hash20& manifest,
      const ObjectFetchContextPtr& context) override;

  RootId parseRootId(folly::StringPiece rootId) override;
  std::string renderRootId(const RootId& rootId) override;
  std::string displayRootId(const RootId& rootId) override;
  ObjectId parseObjectId(folly::StringPiece objectId) override;
  std::string renderObjectId(const ObjectId& objectId) override;

  std::optional<folly::StringPiece> getRepoName() override;

  /**
   * The underlying store's detector, fed object and root ids with their
   * filter stripped.
   */
  std::shared_ptr<WalkDetector> createWalkDetector(
      AbsolutePathPiece mountPath) override;

  /**
   * Encodes an underlying RootId in the RootId format used by
   * FilteredBackingStore. This format is as follows:
   *
   * <originalRootIdLength><originalRootId><filterId>
   *
   * Where originalRootIdLength is a varint representing the length of the
   * original RootId. This is used so we can properly parse out the filterId
   * from the RootID at a later point in time.
   */
  static std::string createFilteredRootId(
      std::string_view originalRootId,
      std::string_view filterId);

  /**
   * Similar to createFilteredRootId, but uses the null filter ID instead of a
   * user provided filter ID.
   */
  static std::string createNullFilteredRootId(std::string_view originalRootId) {
    return createFilteredRootId(originalRootId, kNullFilterId);
  }

  /**
   * Get the underlying BackingStore. This should only be used for operations
   * that need to be made directly on the BackingStore, like getting a TraceBus
   */
  const std::shared_ptr<BackingStore>& getBackingStore() {
    return backingStore_;
  }

  // TODO(T119221752): Implement for all BackingStore subclasses
  int64_t dropAllPendingRequestsFromQueue() override {
    XLOG(
        WARN,
        "dropAllPendingRequestsFromQueue() is not implemented for FilteredBackingStore");
    return 0;
  }

  ObjectId stripObjectId(const ObjectId& id) const override {
    if (isSlOid(id)) {
      return backingStore_->stripObjectId(id);
    }
    return id;
  }

 private:
  std::shared_ptr<BackingStore> backingStore_;
  // Whether backingStore_ is a SaplingBackingStore. Used to optimized
  // unfiltered trees.
  bool isSaplingBackingStore_ = false;

  /**
   * Reference to the eden config, may be a null pointer in unit tests.
   */
  std::shared_ptr<ReloadableConfig> config_;

  // Allows FilteredBackingStore creator to specify how they want to filter
  // paths. This returns true if the given path is filtered in the given
  // filterId
  std::unique_ptr<Filter> filter_;

  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      testCompareBlobObjectsById);
  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      testCompareTreeObjectsById);
  FOLLY_GTEST_FRIEND_TEST(SaplingFilteredBackingStoreTest, testMercurialFFI);
  FOLLY_GTEST_FRIEND_TEST(
      SaplingFilteredBackingStoreTest,
      testMercurialFFINullFilter);
  FOLLY_GTEST_FRIEND_TEST(
      SaplingFilteredBackingStoreTest,
      testMercurialFFIInvalidFOID);
  FOLLY_GTEST_FRIEND_TEST(
      SaplingFilteredBackingStoreTest,
      walkDetectorAcceptsRawAndFilteredIds);
  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      getNonExistent);
  FOLLY_GTEST_FRIEND_TEST(FakeSubstringFilteredBackingStoreTest, getBlob);
  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      co_getBlobMetadata);
  FOLLY_GTEST_FRIEND_TEST(FakeSubstringFilteredBackingStoreTest, getTree);
  FOLLY_GTEST_FRIEND_TEST(FakeSubstringFilteredBackingStoreTest, getRootTree);
  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      restrictedTreePreservedAfterFiltering);
  FOLLY_GTEST_FRIEND_TEST(
      FakeSubstringFilteredBackingStoreTest,
      treeEntryHasAclPreserved);

  folly::coro::now_task<GetRootTreeResult> co_getRootTree(
      const RootId& rootId,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<std::shared_ptr<TreeEntry>> getTreeEntryForObjectId(
      const ObjectId& objectId,
      TreeEntryType treeEntryType,
      const ObjectFetchContextPtr& context) override;

  folly::SemiFuture<GetTreeResult> getTree(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::coro::now_task<GetTreeResult> co_getTree(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::SemiFuture<GetTreeAuxResult> getTreeMetadata(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;
  folly::coro::now_task<GetTreeAuxResult> co_getTreeMetadata(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::SemiFuture<GetBlobResult> getBlob(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::coro::Task<GetBlobResult> co_getBlob(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::coro::now_task<GetBlobAuxResult> co_getBlobMetadata(
      const ObjectId& id,
      const ObjectFetchContextPtr& context) override;

  folly::coro::now_task<folly::Unit> co_prefetchBlobs(
      ObjectIdRange ids,
      const ObjectFetchContextPtr& context) override;

  folly::coro::now_task<std::vector<folly::Try<std::vector<EntryAcl>>>>
  co_getPathAcls(
      const RootId& rootId,
      const std::vector<std::string>& paths,
      const ObjectFetchContextPtr& context) override;

  ImmediateFuture<bool> checkPermission(const ObjectId& manifestId) override;

  /*
   * Does the actual filtering logic for tree and root-tree objects.
   */
  ImmediateFuture<std::unique_ptr<PathMap<TreeEntry>>> filterImpl(
      const TreePtr unfilteredTree,
      RelativePathPiece treePath,
      folly::StringPiece filterId,
      FilteredObjectIdType treeType);

  folly::coro::now_task<std::unique_ptr<PathMap<TreeEntry>>> co_filterImpl(
      const TreePtr unfilteredTree,
      RelativePathPiece treePath,
      folly::StringPiece filterId,
      FilteredObjectIdType treeType);

  /*
   * Determine whether a path is affected by a filter change from One -> Two or
   * vice versa.
   */
  ImmediateFuture<ObjectComparison> pathAffectedByFilterChange(
      RelativePathPiece pathOne,
      RelativePathPiece pathTwo,
      folly::StringPiece filterIdOne,
      folly::StringPiece filterIdTwo);

  /*
   * Returns whether oid a SaplingBackingStore oid (i.e. not wrapped in a
   * FilteredObjectId).
   *
   * This is a special case of a more general "which BackingStore made this
   * ObjectId?" check. The convention between FilteredBackingStore and
   * SaplingBackingStore is to use a unique "type" byte at the start of the
   * ObjectId. Perhaps we should make that an official rule where BackingStores
   * "register" their type bytes.
   */
  bool isSlOid(const ObjectId& oid) const;
};

} // namespace facebook::eden
