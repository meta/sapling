/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <cstdint>

#include "eden/common/utils/OptionSet.h"

namespace facebook::eden {

/**
 * The fields of BlobMetadata and TreeMetadata. A set of them names the fields
 * a caller wants, or the fields a BlobMetadata or TreeMetadata has.
 */
struct MetadataFields : OptionSet<MetadataFields, uint32_t> {};

/** BlobMetadata::size */
inline constexpr auto METADATA_SIZE = MetadataFields::raw(1 << 0);
/** BlobMetadata::sha1 */
inline constexpr auto METADATA_SHA1 = MetadataFields::raw(1 << 1);
/** BlobMetadata::blake3 */
inline constexpr auto METADATA_BLAKE3 = MetadataFields::raw(1 << 2);
/** TreeMetadata::digestHash */
inline constexpr auto METADATA_DIGEST_HASH = MetadataFields::raw(1 << 3);
/** TreeMetadata::digestSize */
inline constexpr auto METADATA_DIGEST_SIZE = MetadataFields::raw(1 << 4);

} // namespace facebook::eden
