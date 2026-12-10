/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <rust/cxx.h>
#include <string>
#include "eden/common/utils/ImmediateFuture.h"
#include "eden/common/utils/PathFuncs.h"
#include "eden/fs/model/Hash.h"
#include "eden/fs/model/ObjectId.h"

namespace facebook::eden {

class SaplingObjectIdView;

/**
 * SaplingObjectId represents SaplingBackingStore's ObjectId format, which
 * embeds the 20 byte Sapling hash and optionally the file/tree path.
 */
class SaplingObjectId {
 public:
  /**
   * An uninitialized SaplingObjectId that contains a kZeroHash and an empty
   * path.
   */
  SaplingObjectId() = default;

  /**
   * Construct a SaplingObjectId from an ObjectId. Throws an exception if
   * oid does not contain a valid SaplingObjectId.
   */
  explicit SaplingObjectId(const ObjectId& oid);

  /**
   * Construct a SaplingObjectId from a StringPiece. Throws an exception if
   * oid does not contain a valid SaplingObjectId.
   */
  explicit SaplingObjectId(folly::StringPiece value, bool validate = true);

  /**
   * Construct a SaplingObjectId from constituent hash and path. Encodes type as
   * TYPE_HG_ID_WITH_PATH.
   */
  SaplingObjectId(const Hash20& slHash, RelativePathPiece path);

  /**
   * Construct a SaplingObjectId from constituent hash and dir+name. Encodes
   * type as TYPE_HG_ID_WITH_PATH.
   */
  SaplingObjectId(
      const Hash20& slHash,
      RelativePathPiece dir,
      PathComponentPiece name);

  /**
   * Construct a SaplingObjectId from hash only. Encodes type as
   * TYPE_HG_ID_NO_PATH.
   */
  explicit SaplingObjectId(const Hash20& slHash);

  /**
   * Construct a SaplingObjectId by copying from a SaplingObjectIdView.
   */
  /* implicit */ SaplingObjectId(const SaplingObjectIdView& view);

  /**
   * Turn this SaplingObjectId into an ObjectId.
   */
  ObjectId oid() && {
    return std::move(value_);
  }

  /**
   * Return a reference to the path part of the SaplingObjectId, or empty if not
   * present.
   */
  RelativePathPiece path() const noexcept;

  /**
   * Return a reference to the node (AKA hash) part of the SaplingObjectId.
   */
  const Hash20& node() const noexcept;

  folly::ByteRange data() const {
    return value_.getBytes();
  }

  SaplingObjectIdView view() const;

  rust::Slice<const uint8_t> rustData() const {
    const auto bytes = value_.getBytes();
    return rust::Slice<const uint8_t>{bytes.data(), bytes.size()};
  }

  rust::Slice<const uint8_t> rustNode() const {
    return rust::Slice<const uint8_t>{
        node().getBytes().data(), Hash20::RAW_SIZE};
  }

  bool operator==(const SaplingObjectId&) const;
  bool operator<(const SaplingObjectId&) const;

  size_t getHashCode() const noexcept {
    return value_.getHashCode();
  }

  /**
   * Return whether oid starts with a valid SaplingObjectId type byte.
   */
  static bool hasValidType(const ObjectId& oid);

  /**
   * The TYPE_HG_ID_NO_PATH id of the object that oid names: its node, without
   * its path and its metadata. oid has to pass hasValidType.
   */
  static ObjectId nodeOnly(const ObjectId& oid);

  /**
   * The type in the first byte of the Object ID. An Object ID of either type
   * can carry metadata between that byte and the manifest ID: see
   * EmbeddedMetadata.h.
   */
  enum Type : uint8_t {
    // If the Object ID's type is 1, then it contains a 20-byte manifest ID
    // followed by the path. This is a temporary scheme until HgImporter is
    // gone.
    TYPE_HG_ID_WITH_PATH = 0x01,

    // If the Object ID's type is 2, it contains a 20-byte manifest ID and
    // nothing after it. This scheme requires use of EdenSCM/EdenAPI fetches
    // that do not take a path parameter.
    TYPE_HG_ID_NO_PATH = 0x02,
  };

 private:
  /**
   * The serialized data as written in ObjectId.
   */
  ObjectId value_;
};

/**
 * Shorter alias for convenience.
 */
using SlOid = SaplingObjectId;

/**
 * Validate data found in a SaplingObjectId value string.
 *
 * Throws exception if value is invalid.
 */
void validateSlOid(folly::StringPiece value);

/**
 * SaplingObjectIdView provides non-owning access to a SaplingObjectId stored
 * in an ObjectId, without allocating or copying.
 */
class SaplingObjectIdView {
 public:
  /**
   * Construct a view from an ObjectId reference. The ObjectId must outlive
   * this view and must contain a valid SaplingObjectId.
   */
  explicit SaplingObjectIdView(const ObjectId& oid);

  /**
   * Construct a view from a SaplingObjectId reference. The SaplingObjectId
   * must outlive this view.
   */
  /* implicit */ SaplingObjectIdView(const SaplingObjectId& slOid);

  explicit SaplingObjectIdView(folly::ByteRange data);

  /**
   * Whether the id is of the type that has a path, which can be empty.
   */
  bool hasPath() const noexcept;

  RelativePathPiece path() const noexcept;

  const Hash20& node() const noexcept;

  folly::ByteRange data() const {
    return value_;
  }

  rust::Slice<const uint8_t> rustData() const {
    return rust::Slice<const uint8_t>{value_.data(), value_.size()};
  }

  rust::Slice<const uint8_t> rustNode() const {
    return rust::Slice<const uint8_t>{
        node().getBytes().data(), Hash20::RAW_SIZE};
  }

 private:
  const folly::ByteRange value_;
};

/**
 * Shorter alias for convenience.
 */
using SlOidView = SaplingObjectIdView;

} // namespace facebook::eden

namespace std {
template <>
struct hash<facebook::eden::SaplingObjectId> {
  size_t operator()(
      const facebook::eden::SaplingObjectId& hash) const noexcept {
    return hash.getHashCode();
  }
};
} // namespace std

template <>
struct fmt::formatter<facebook::eden::SaplingObjectId> {
  constexpr auto parse(format_parse_context& ctx) {
    return ctx.begin();
  }

  template <typename Context>
  auto format(const facebook::eden::SaplingObjectId& oid, Context& ctx) const {
    return fmt::format_to(
        ctx.out(), "{}", facebook::eden::SaplingObjectIdView{oid.data()});
  }
};

template <>
struct fmt::formatter<facebook::eden::SaplingObjectIdView> {
  constexpr auto parse(format_parse_context& ctx) {
    return ctx.begin();
  }

  template <typename Context>
  auto format(const facebook::eden::SaplingObjectIdView& oid, Context& ctx)
      const {
    auto out = ctx.out();
    out = fmt::format_to(out, "node={}", oid.node());
    if (oid.hasPath()) {
      out = fmt::format_to(out, " path={}", oid.path());
    }
    return std::move(out);
  }
};
