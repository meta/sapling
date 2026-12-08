/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <cstdint>
#include <optional>

#include "eden/fs/model/BlobMetadataFwd.h"
#include "eden/fs/model/Hash.h"
#include "eden/fs/model/MetadataFields.h"

namespace facebook::eden {

/**
 * What is known about a blob besides its contents. A backing store may know
 * only some of it, so any field can be missing.
 */
class BlobMetadata {
 public:
  /**
   * The fields that have a value.
   */
  MetadataFields fields() const {
    return (size ? METADATA_SIZE : MetadataFields{}) |
        (sha1 ? METADATA_SHA1 : MetadataFields{}) |
        (blake3 ? METADATA_BLAKE3 : MetadataFields{});
  }

  /**
   * Take from `other` the fields that this is missing.
   */
  void merge(const BlobMetadata& other) {
    if (!size) {
      size = other.size;
    }
    if (!sha1) {
      sha1 = other.sha1;
    }
    if (!blake3) {
      blake3 = other.blake3;
    }
  }

  /** The SHA-1 of the contents. */
  std::optional<Hash20> sha1;
  /** The BLAKE3 of the contents. */
  std::optional<Hash32> blake3;
  /** The size of the contents in bytes. */
  std::optional<uint64_t> size;
};

} // namespace facebook::eden
