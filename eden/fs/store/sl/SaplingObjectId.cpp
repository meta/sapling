/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/store/sl/SaplingObjectId.h"

#include <fmt/core.h>
#include <folly/logging/xlog.h>

#include "eden/common/utils/Throw.h"
#include "eden/fs/model/EmbeddedMetadata.h"

using folly::ByteRange;
using folly::Endian;
using folly::StringPiece;
using std::string;

namespace facebook::eden {

// SlOid prefix length (type byte and 20 byte node)
constexpr size_t slOidLenSansPath = Hash20::RAW_SIZE + 1;

namespace {

/**
 * Builds an ObjectId from a type byte, the node, and the pieces of the path.
 */
ObjectId makeOid(
    SaplingObjectId::Type type,
    const Hash20& slHash,
    std::initializer_list<std::string_view> pathPieces) {
  size_t size = slOidLenSansPath;
  for (const auto piece : pathPieces) {
    size += piece.size();
  }
  return ObjectId::create(size, [&](folly::MutableByteRange out) {
    auto* p = out.data();
    *p++ = type;
    p = std::copy_n(slHash.getBytes().data(), Hash20::RAW_SIZE, p);
    for (const auto piece : pathPieces) {
      p = std::copy_n(piece.data(), piece.size(), p);
    }
  });
}

/**
 * The path of a valid SaplingObjectId, which follows its node.
 */
RelativePathPiece pathOf(folly::ByteRange value) noexcept {
  const EmbeddedMetadataView view{value};
  if (view.type() != SaplingObjectId::TYPE_HG_ID_WITH_PATH) {
    return RelativePathPiece{};
  }
  // The id was built with a known good RelativePath, or validated on
  // construction. We can skip the sanity check here.
  return RelativePathPiece{
      folly::StringPiece{view.storeBytes().subpiece(Hash20::RAW_SIZE)},
      detail::SkipPathSanityCheck{}};
}

/**
 * The node of a valid SaplingObjectId: it follows the type byte, or the
 * metadata of an id that carries some.
 */
const Hash20& nodeOf(folly::ByteRange value) noexcept {
  if (value.empty()) {
    return kZeroHash;
  }
  return *reinterpret_cast<const Hash20*>(
      EmbeddedMetadataView{value}.storeBytes().data());
}

} // namespace

SaplingObjectId::SaplingObjectId(const Hash20& slHash, RelativePathPiece path)
    : value_{makeOid(TYPE_HG_ID_WITH_PATH, slHash, {path.view()})} {}

SaplingObjectId::SaplingObjectId(
    const Hash20& slHash,
    RelativePathPiece dir,
    PathComponentPiece name)
    : value_{makeOid(
          TYPE_HG_ID_WITH_PATH,
          slHash,
          {dir.view(),
           dir.empty() ? std::string_view{} : kDirSeparatorStr,
           name.view()})} {}

SaplingObjectId::SaplingObjectId(const Hash20& slHash)
    : value_{makeOid(TYPE_HG_ID_NO_PATH, slHash, {})} {}

SaplingObjectId::SaplingObjectId(const SaplingObjectIdView& view)
    : value_{view.data()} {}

SaplingObjectId::SaplingObjectId(folly::StringPiece value, bool validate)
    : value_{folly::ByteRange{value}} {
  if (validate) {
    validateSlOid(value);
  } else {
    XDCHECK((validateSlOid(value), true));
  }
}

SaplingObjectId::SaplingObjectId(const ObjectId& oid) : value_{oid} {
  validateSlOid(folly::StringPiece{value_.getBytes()});
}

bool SaplingObjectId::hasValidType(const ObjectId& oid) {
  const EmbeddedMetadataView view{oid};
  // A type, then the 20 byte node.
  return (view.type() == TYPE_HG_ID_WITH_PATH ||
          view.type() == TYPE_HG_ID_NO_PATH) &&
      view.storeBytes().size() >= Hash20::RAW_SIZE;
}

ObjectId SaplingObjectId::nodeOnly(const ObjectId& oid) {
  XDCHECK(hasValidType(oid));
  return makeOid(TYPE_HG_ID_NO_PATH, nodeOf(oid.getBytes()), {});
}

RelativePathPiece SaplingObjectId::path() const noexcept {
  XDCHECK((validateSlOid(folly::StringPiece{value_.getBytes()}), true));
  return pathOf(value_.getBytes());
}

const Hash20& SaplingObjectId::node() const noexcept {
  XDCHECK((validateSlOid(folly::StringPiece{value_.getBytes()}), true));
  return nodeOf(value_.getBytes());
}

SaplingObjectIdView SaplingObjectId::view() const {
  return SaplingObjectIdView{data()};
}

bool SaplingObjectId::operator==(const SaplingObjectId& otherHash) const {
  return value_.bytesEqual(otherHash.value_);
}

bool SaplingObjectId::operator<(const SaplingObjectId& otherHash) const {
  return value_.bytesLess(otherHash.value_);
}

void validateSlOid(folly::StringPiece value) {
  if (value.empty()) {
    // Special case - empty value is okay.
    return;
  }

  const EmbeddedMetadataView view{folly::ByteRange{value}};
  // The node, then the path.
  const auto storeBytes = folly::StringPiece{view.storeBytes()};
  if (view.type() == SaplingObjectId::TYPE_HG_ID_WITH_PATH) {
    if (storeBytes.size() < Hash20::RAW_SIZE) {
      throwf<std::invalid_argument>(
          "Invalid SaplingObjectId size for TYPE_HG_ID_WITH_PATH: size {}",
          value.size());
    }
    // Validate the path.
    (void)RelativePathPiece{
        std::string_view{storeBytes}.substr(Hash20::RAW_SIZE)};
  } else if (view.type() == SaplingObjectId::TYPE_HG_ID_NO_PATH) {
    if (storeBytes.size() != Hash20::RAW_SIZE) {
      throwf<std::invalid_argument>(
          "Invalid SaplingObjectId size for TYPE_HG_ID_NO_PATH: size {}",
          value.size());
    }
  } else {
    throwf<std::invalid_argument>(
        "Unknown SaplingObjectId type: size {}, type {}",
        value.size(),
        value[0]);
  }
}

SaplingObjectIdView::SaplingObjectIdView(const ObjectId& oid)
    : value_{oid.getBytes()} {
  validateSlOid(folly::StringPiece(value_));
}

SaplingObjectIdView::SaplingObjectIdView(const SaplingObjectId& slOid)
    : value_{slOid.data()} {}

SaplingObjectIdView::SaplingObjectIdView(folly::ByteRange data) : value_{data} {
  validateSlOid(folly::StringPiece(value_));
}

bool SaplingObjectIdView::hasPath() const noexcept {
  return EmbeddedMetadataView{value_}.type() ==
      SaplingObjectId::TYPE_HG_ID_WITH_PATH;
}

RelativePathPiece SaplingObjectIdView::path() const noexcept {
  return pathOf(value_);
}

const Hash20& SaplingObjectIdView::node() const noexcept {
  return nodeOf(value_);
}

} // namespace facebook::eden
