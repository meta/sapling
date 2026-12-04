/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/model/ObjectId.h"

#include <folly/Conv.h>
#include <folly/String.h>
#include <folly/io/Cursor.h>
#include <folly/io/IOBuf.h>
#include <folly/memory/Malloc.h>
#include <folly/ssl/OpenSSLHash.h>
#include <limits>
#include <new>
#include <string>

#include "eden/common/utils/Throw.h"
#include "eden/fs/model/Hash.h"

using folly::ByteRange;
using folly::range;
using folly::ssl::OpenSSLHash;

namespace facebook::eden {

std::string ObjectId::asHexString() const {
  auto bytes = getBytes();
  std::string result;
  folly::hexlify(bytes, result);
  return result;
}

std::string ObjectId::asString() const {
  auto bytes = getBytes();
  return std::string(reinterpret_cast<const char*>(bytes.data()), bytes.size());
}

ObjectId::Rep* FOLLY_NULLABLE ObjectId::allocate(size_t size) {
  if (size == 0) {
    return nullptr;
  }
  if (size > std::numeric_limits<uint32_t>::max()) {
    throw_<std::length_error>("ObjectId of ", size, " bytes is too large");
  }
  return new (folly::checkedMalloc(sizeof(Rep) + size)) Rep;
}

size_t ObjectId::getHashCode() const noexcept {
  const auto* p = reinterpret_cast<const char*>(data());
  size_t n = size_;

  if (UNLIKELY(n < sizeof(uint64_t))) {
    size_t rv = 0;
    if (n != 0) {
      memcpy(&rv, p, n);
    }
    return rv;
  }

  // unaligned load of tail
  size_t rv;
  size_t incrementSize = sizeof(uint64_t);
  memcpy(&rv, p + (n - incrementSize), incrementSize);
  for (const char* end = p + (n - incrementSize); p < end; p += incrementSize) {
    size_t x;
    memcpy(&x, p, incrementSize);
    rv ^= x;
  }
  return rv;
}

ObjectId ObjectId::sha1(const folly::IOBuf& buf) {
  Hash20::Storage hashBytes;
  OpenSSLHash::sha1(range(hashBytes), buf);
  return ObjectId{hashBytes};
}

ObjectId ObjectId::sha1(ByteRange data) {
  Hash20::Storage hashBytes;
  OpenSSLHash::sha1(range(hashBytes), data);
  return ObjectId{hashBytes};
}

void ObjectId::throwInvalidArgument(const char* message, size_t number) {
  throw_<std::invalid_argument>(message, number);
}

} // namespace facebook::eden
