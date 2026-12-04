/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

#pragma once

#include <folly/Range.h>
#include <folly/container/FBVector.h>
#include <folly/futures/Future.h>
#include <rust/cxx.h>
#include <cstdint>
#include <memory>
#include <optional>
#include <stdexcept>
#include <string_view>
#include <utility>

#include "SaplingBackingStoreError.h"
#include "eden/common/utils/CaseSensitivity.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/config/HgObjectIdFormat.h"
#include "eden/fs/model/Hash.h"
#include "eden/fs/model/ObjectId.h"
#include "eden/fs/model/Tree.h"
#include "eden/fs/model/TreeEntry.h"
#include "eden/fs/model/TreeFwd.h"
#include "eden/fs/model/TreeMetadata.h"
#include "eden/fs/model/TreeMetadataFwd.h"
#include "eden/fs/store/sl/SaplingObjectId.h"

namespace facebook::eden {
class EdenFsEventsLogger;
}

namespace sapling {

struct TreeAuxData;
struct Blob;
struct FileAuxData;
class TreeBuilder;

/**
 * Resolver used in the processing of getTreeBatch requests.
 */
struct GetTreeBatchResolver {
  explicit GetTreeBatchResolver(
      folly::FunctionRef<void(size_t, folly::Try<facebook::eden::TreePtr>)>
          resolve)
      : resolve{std::move(resolve)} {}

  folly::FunctionRef<void(size_t, folly::Try<facebook::eden::TreePtr>)> resolve;
};

/**
 * Resolver used in the processing of getTreeMetadataBatch requests.
 */
struct GetTreeAuxBatchResolver {
  explicit GetTreeAuxBatchResolver(
      folly::FunctionRef<void(size_t, folly::Try<std::shared_ptr<TreeAuxData>>)>
          resolve)
      : resolve{std::move(resolve)} {}

  folly::FunctionRef<void(size_t, folly::Try<std::shared_ptr<TreeAuxData>>)>
      resolve;
};

/**
 * Resolver used in the processing of getBlobBatch requests.
 */
struct GetBlobBatchResolver {
  explicit GetBlobBatchResolver(
      folly::FunctionRef<
          void(size_t, folly::Try<std::unique_ptr<folly::IOBuf>>)> resolve)
      : resolve{std::move(resolve)} {}

  folly::FunctionRef<void(size_t, folly::Try<std::unique_ptr<folly::IOBuf>>)>
      resolve;
};

/**
 * Resolver used in the processing of getBlobMetadataBatch requests.
 */
struct GetFileAuxBatchResolver {
  explicit GetFileAuxBatchResolver(
      folly::FunctionRef<void(size_t, folly::Try<std::shared_ptr<FileAuxData>>)>
          resolve)
      : resolve{std::move(resolve)} {}

  folly::FunctionRef<void(size_t, folly::Try<std::shared_ptr<FileAuxData>>)>
      resolve;
};

void sapling_backingstore_get_tree_batch_handler(
    std::shared_ptr<GetTreeBatchResolver> resolver,
    size_t index,
    std::unique_ptr<SaplingBackingStoreError> error,
    std::unique_ptr<TreeBuilder> builder);

void sapling_backingstore_get_tree_aux_batch_handler(
    std::shared_ptr<GetTreeAuxBatchResolver> resolver,
    size_t index,
    std::unique_ptr<SaplingBackingStoreError> error,
    std::shared_ptr<TreeAuxData> aux);

void sapling_backingstore_get_blob_batch_handler(
    std::shared_ptr<GetBlobBatchResolver> resolver,
    size_t index,
    std::unique_ptr<SaplingBackingStoreError> error,
    std::unique_ptr<folly::IOBuf> blob);

void sapling_backingstore_get_file_aux_batch_handler(
    std::shared_ptr<GetFileAuxBatchResolver> resolver,
    size_t index,
    std::unique_ptr<SaplingBackingStoreError> error,
    std::shared_ptr<FileAuxData> aux);

/** Forward a serialized EdenSample to EdenFS's process-wide XplatLogger. */
void sapling_backingstore_log_edenfs_event(
    const facebook::eden::EdenFsEventsLogger& logger,
    rust::Str sampleJson);

// Helper so that Rust can construct an eden Tree "natively" with no
// intermediate objects.
class TreeBuilder {
 public:
  explicit TreeBuilder(
      facebook::eden::SaplingObjectId slOid,
      facebook::eden::CaseSensitivity caseSensitive,
      facebook::eden::HgObjectIdFormat objectIdFormat)
      : oid_{std::move(slOid)},
        caseSensitive_{caseSensitive},
        objectIdFormat_{objectIdFormat} {}

  // Add tree entry (no aux data available).
  void add_entry(
      rust::Str name,
      const std::array<uint8_t, 20>& hg_node,
      facebook::eden::TreeEntryType ttype,
      bool is_restricted,
      bool has_acl);

  // Add tree entry with aux data.
  void add_entry_with_aux_data(
      rust::Str name,
      const std::array<uint8_t, 20>& hg_node,
      facebook::eden::TreeEntryType ttype,
      const uint64_t size,
      const std::array<uint8_t, 20>& sha1,
      const std::array<uint8_t, 32>& blake3,
      bool is_restricted,
      bool has_acl);

  // Set aux data for tree itself (if available).
  void set_aux_data(const std::array<uint8_t, 32>& digest, uint64_t size);

  // Reserve space in vector for `size` entries.
  void reserve(size_t size) {
    entries_.reserve(size);
  }

  // Mark tree as "missing", causing `build()` to return `nullptr`.
  void mark_missing() {
    missing_ = true;
  }

  // Construct the Tree.
  facebook::eden::TreePtr build();

 private:
  // Emplace entry into our vector and perform some bookkeeping.
  void emplace_entry(rust::Str name, facebook::eden::TreeEntry&& entry);

  // Construct oid for an entry with given name.
  facebook::eden::ObjectId make_entry_oid(
      const std::array<uint8_t, 20>& hg_node,
      rust::Str name);

  folly::fbvector<
      std::pair<facebook::eden::PathComponent, facebook::eden::TreeEntry>>
      entries_;
  facebook::eden::SaplingObjectId oid_;
  facebook::eden::TreeMetadataPtr auxData_;
  facebook::eden::CaseSensitivity caseSensitive_;
  facebook::eden::HgObjectIdFormat objectIdFormat_;
  bool missing_ = false;
};

std::unique_ptr<TreeBuilder> new_builder(
    bool caseSensitive,
    facebook::eden::HgObjectIdFormat oidFormat,
    const rust::Slice<const uint8_t> oid);

} // namespace sapling
