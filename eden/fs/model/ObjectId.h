/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#pragma once

#include <fmt/core.h>
#include <folly/CppAttributes.h>
#include <folly/Range.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <cstring>
#include <iosfwd>
#include <string>
#include <utility>

namespace folly {
class IOBuf;
}

namespace facebook::eden {

/**
 * Identifies tree and blob objects.
 *
 * An ObjectId is an immutable, variable length string of bytes whose meaning
 * is defined by the BackingStore that produced it, except for how it starts:
 * with a byte that holds a type, and possibly with metadata about the object
 * after that byte. See EmbeddedMetadata.h.
 *
 * Copies of an ObjectId share one reference counted allocation, so copying
 * costs an atomic increment and never allocates. An ObjectId may be copied
 * and destroyed concurrently from multiple threads; like any value, one
 * instance must not be assigned while another thread reads it.
 */
class ObjectId {
 public:
  /**
   * Create an empty object id. Does not allocate.
   */
  ObjectId() noexcept = default;

  explicit ObjectId(folly::ByteRange bytes)
      : ObjectId{create(bytes.size(), [&](folly::MutableByteRange out) {
          if (!bytes.empty()) {
            memcpy(out.data(), bytes.data(), bytes.size());
          }
        })} {}

  explicit ObjectId(folly::StringPiece bytes)
      : ObjectId{folly::ByteRange{bytes}} {}

  ObjectId(const ObjectId& other) noexcept
      : rep_{other.rep_}, size_{other.size_} {
    if (rep_) {
      rep_->refs.fetch_add(1, std::memory_order_relaxed);
    }
  }

  /**
   * The moved-from ObjectId is empty.
   */
  ObjectId(ObjectId&& other) noexcept
      : rep_{std::exchange(other.rep_, nullptr)},
        size_{std::exchange(other.size_, 0)} {}

  ObjectId& operator=(const ObjectId& other) noexcept {
    ObjectId{other}.swap(*this);
    return *this;
  }

  ObjectId& operator=(ObjectId&& other) noexcept {
    ObjectId{std::move(other)}.swap(*this);
    return *this;
  }

  ~ObjectId() {
    if (rep_ && rep_->refs.fetch_sub(1, std::memory_order_acq_rel) == 1) {
      free(rep_);
    }
  }

  void swap(ObjectId& other) noexcept {
    std::swap(rep_, other.rep_);
    std::swap(size_, other.size_);
  }

  /**
   * Create an ObjectId of `size` bytes with a single allocation. `fill` is
   * called once with the uninitialized bytes and must write all of them.
   */
  template <typename Fill>
  static ObjectId create(size_t size, Fill&& fill) {
    ObjectId id{allocate(size), size};
    fill(folly::MutableByteRange{id.mutableData(), size});
    return id;
  }

  /**
   * Compute the SHA1 hash of an IOBuf chain.
   */
  static ObjectId sha1(const folly::IOBuf& buf);

  /**
   * Compute the SHA1 hash of a std::string.
   */
  static ObjectId sha1(const std::string& str) {
    return sha1(folly::ByteRange{folly::StringPiece{str}});
  }

  /**
   * Compute the SHA1 hash of a ByteRange.
   */
  static ObjectId sha1(folly::ByteRange data);

  static ObjectId fromHex(folly::StringPiece hex) {
    if (hex.size() % 2 != 0) {
      throwInvalidArgument(
          "incorrect data size for Hash constructor from string: ", hex.size());
    }
    return create(hex.size() / 2, [&](folly::MutableByteRange out) {
      for (size_t i = 0; i < out.size(); i++) {
        out[i] = hexByteAt(hex, i);
      }
    });
  }

  /**
   * Returns bytes content of the ObjectId
   */
  folly::ByteRange getBytes() const {
    return folly::ByteRange{data(), size_};
  }

  char operator[](size_t pos) const {
    return static_cast<char>(data()[pos]);
  }

  /**
   * Returns size of this ObjectId
   */
  size_t size() const {
    return size_;
  }

  /** @return [lowercase] hex representation of this ObjectId. */
  std::string toLogString() const {
    return asHexString();
  }

  /**
   * Returns the ObjectId with its uninterpreted bytes encoded in hexadecimal.
   * Primarily used in tests and toLogString().
   */
  std::string asHexString() const;

  /** @return bytes of this ObjectId. */
  std::string asString() const;

  /**
   * Computes a hash for this ObjectID.
   *
   * Short ObjectIDs hash to themselves as we assume the ObjectID itself has
   * high entropy. Long ObjectIDs are hashed by mixing the bits of the ID
   * together with a XOR operation. This is okay since we assume at least one
   * eight byte range in the ObjectID has high entropy and XORing with that
   * range will give us a decent hash.
   */
  size_t getHashCode() const noexcept;

  /**
   * Returns true if the two ObjectIds are equal, compared byte-by-byte. If
   * interested in whether two objects have the same contents, consider
   * ObjectStore::areObjectsKnownIdentical or BackingStore::compareObjectsById
   * instead.
   */
  bool bytesEqual(const ObjectId& that) const noexcept {
    if (size_ != that.size_) {
      return false;
    }
    // Copies of one ObjectId share their bytes.
    return rep_ == that.rep_ || memcmp(data(), that.data(), size_) == 0;
  }

  /**
   * Returns true if getBytes() < that.getBytes().
   *
   * Primarily intended for use by the std::less specialization.
   */
  bool bytesLess(const ObjectId& that) const noexcept {
    const auto common = std::min(size_, that.size_);
    const int cmp = common == 0 ? 0 : memcmp(data(), that.data(), common);
    return cmp < 0 || (cmp == 0 && size_ < that.size_);
  }

  /**
   * Equality comparison. Be careful. Two ObjectIds may compare different even
   * if they reference the same content. See the documentation for `bytesEqual`
   * for alternatives.
   */
  friend bool operator==(const ObjectId& lhs, const ObjectId& rhs) {
    return lhs.bytesEqual(rhs);
  }

  friend bool operator!=(const ObjectId& lhs, const ObjectId& rhs) {
    return !(lhs == rhs);
  }

 private:
  /**
   * The header of the allocation that holds an ObjectId's bytes. The bytes
   * follow it directly.
   */
  struct Rep {
    std::atomic<uint32_t> refs{1};
  };

  ObjectId(Rep* rep, size_t size) noexcept
      : rep_{rep}, size_{static_cast<uint32_t>(size)} {}

  /**
   * Returns null for size 0.
   */
  static Rep* FOLLY_NULLABLE allocate(size_t size);

  const uint8_t* data() const {
    return rep_ ? reinterpret_cast<const uint8_t*>(rep_ + 1) : nullptr;
  }

  uint8_t* mutableData() {
    return rep_ ? reinterpret_cast<uint8_t*>(rep_ + 1) : nullptr;
  }

  static constexpr char hexByteAt(folly::StringPiece hex, size_t index) {
    return (nibbleToHex(hex.data()[index * 2]) * 16) +
        nibbleToHex(hex.data()[(index * 2) + 1]);
  }
  static constexpr char nibbleToHex(char c) {
    if ('0' <= c && c <= '9') {
      return c - '0';
    } else if ('a' <= c && c <= 'f') {
      return 10 + c - 'a';
    } else if ('A' <= c && c <= 'F') {
      return 10 + c - 'A';
    } else {
      throwInvalidArgument(
          "invalid hex digit supplied to Hash constructor from string: ", c);
    }
  }

  [[noreturn]] static void throwInvalidArgument(
      const char* message,
      size_t number);

  Rep* rep_{nullptr};
  uint32_t size_{0};
};

static_assert(sizeof(ObjectId) == 16);

using ObjectIdRange = folly::Range<const ObjectId*>;

/**
 * The meaning of an ObjectId is defined by the BackingStore implementation.
 * Allow it to also define how object IDs are parsed and rendered at API
 * boundaries such as Thrift.
 */
class ObjectIdCodec {
 public:
  virtual ~ObjectIdCodec() = default;

  /**
   * Parse the string as an ObjectId.
   */
  virtual ObjectId parseObjectId(folly::StringPiece objectId) = 0;
  virtual std::string renderObjectId(const ObjectId& objectId) = 0;
};

} // namespace facebook::eden

namespace std {

template <>
struct less<facebook::eden::ObjectId> {
  bool operator()(
      const facebook::eden::ObjectId& lhs,
      const facebook::eden::ObjectId& rhs) const noexcept {
    return lhs.bytesLess(rhs);
  }
};

template <>
struct hash<facebook::eden::ObjectId> {
  size_t operator()(const facebook::eden::ObjectId& hash) const noexcept {
    return hash.getHashCode();
  }
};

} // namespace std

template <>
struct fmt::formatter<facebook::eden::ObjectId> {
  constexpr auto parse(fmt::format_parse_context& ctx) {
    return ctx.begin();
  }

  template <typename Context>
  auto format(const facebook::eden::ObjectId& id, Context& ctx) const {
    auto out = ctx.out();
    constexpr char hexValues[] = "0123456789abcdef";

    auto bytes = id.getBytes();
    for (unsigned char b : bytes) {
      *out++ = hexValues[b >> 4];
      *out++ = hexValues[b & 0x0f];
    }
    return out;
  }
};
