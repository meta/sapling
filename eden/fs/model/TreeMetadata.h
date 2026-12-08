/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <cstdint>
#include <optional>

#include "eden/fs/model/Hash.h"
#include "eden/fs/model/MetadataFields.h"
#include "eden/fs/model/TreeMetadataFwd.h"

namespace facebook::eden {

/**
 * What is known about a tree besides its entries: the digest of its
 * augmented manifest in the RE CAS. Note: digestSize != stat(tree).st_size.
 * A backing store may know only some of it, so any field can be missing.
 */
class TreeMetadata {
 public:
  TreeMetadata() = default;

  TreeMetadata(const std::optional<Hash32>& digestHash, uint64_t digestSize)
      : digestHash{digestHash}, digestSize{digestSize} {}

  /**
   * The fields that have a value.
   */
  MetadataFields fields() const {
    return (digestHash ? METADATA_DIGEST_HASH : MetadataFields{}) |
        (digestSize ? METADATA_DIGEST_SIZE : MetadataFields{});
  }

  /**
   * Take from `other` the fields that this is missing.
   */
  void merge(const TreeMetadata& other) {
    if (!digestHash) {
      digestHash = other.digestHash;
    }
    if (!digestSize) {
      digestSize = other.digestSize;
    }
  }

  std::optional<Hash32> digestHash;
  std::optional<uint64_t> digestSize;
};

} // namespace facebook::eden
