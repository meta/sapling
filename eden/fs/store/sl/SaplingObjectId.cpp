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
  folly::ByteRange bytes = oid.getBytes();
  // A type byte, then the 20 byte node.
  return bytes.size() >= 21 &&
      (bytes[0] == TYPE_HG_ID_WITH_PATH || bytes[0] == TYPE_HG_ID_NO_PATH);
}

RelativePathPiece SaplingObjectId::path() const noexcept {
  const auto value = folly::StringPiece{value_.getBytes()};
  XDCHECK((validateSlOid(value), true));
  if (value.empty() || value[0] == TYPE_HG_ID_NO_PATH) {
    return RelativePathPiece{};
  } else {
    // value_ was built with a known good RelativePath, or validated on
    // construction. We can skip the sanity check here.
    return RelativePathPiece{
        value.subpiece(slOidLenSansPath), detail::SkipPathSanityCheck{}};
  }
}

const Hash20& SaplingObjectId::node() const noexcept {
  const auto value = value_.getBytes();
  XDCHECK((validateSlOid(folly::StringPiece{value}), true));
  if (value.empty()) {
    return kZeroHash;
  } else {
    return *reinterpret_cast<const Hash20*>(value.data() + 1);
  }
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

  auto type = value[0];
  switch (type) {
    case SaplingObjectId::TYPE_HG_ID_WITH_PATH:
      if (value.size() < slOidLenSansPath) {
        throwf<std::invalid_argument>(
            "Invalid SaplingObjectId size for TYPE_HG_ID_WITH_PATH: size {}",
            value.size());
      }
      // Validate the path.
      (void)RelativePathPiece{std::string_view{value}.substr(slOidLenSansPath)};
      break;
    case SaplingObjectId::TYPE_HG_ID_NO_PATH:
      if (value.size() != slOidLenSansPath) {
        throwf<std::invalid_argument>(
            "Invalid SaplingObjectId size for TYPE_HG_ID_NO_PATH: size {}",
            value.size());
      }
      break;
    default:
      throwf<std::invalid_argument>(
          "Unknown SaplingObjectId type: size {}, type {}", value.size(), type);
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

RelativePathPiece SaplingObjectIdView::path() const noexcept {
  if (value_.empty() || value_[0] == SaplingObjectId::TYPE_HG_ID_NO_PATH) {
    return RelativePathPiece{};
  } else {
    // value_ was validated on construction. We can skip the sanity check here.
    return RelativePathPiece{
        folly::StringPiece(value_).subpiece(21), detail::SkipPathSanityCheck{}};
  }
}

const Hash20& SaplingObjectIdView::node() const noexcept {
  if (value_.empty()) {
    return kZeroHash;
  } else {
    return *reinterpret_cast<const Hash20*>(value_.data() + 1);
  }
}

} // namespace facebook::eden
