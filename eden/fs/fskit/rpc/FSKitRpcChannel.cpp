/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include "eden/fs/fskit/rpc/FSKitRpcChannel.h"

#include <folly/Exception.h>
#include <folly/ExceptionWrapper.h>
#include <folly/chrono/Conv.h>
#include <folly/executors/CPUThreadPoolExecutor.h>
#include <folly/executors/thread_factory/InitThreadFactory.h>
#include <folly/executors/thread_factory/NamedThreadFactory.h>
#include <folly/futures/Future.h>
#include <folly/io/IOBuf.h>
#include <folly/logging/xlog.h>
#include <folly/small_vector.h>
#include <google/protobuf/io/coded_stream.h>

#include <dirent.h>
#include <poll.h>
#include <sys/event.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>
#include <algorithm>
#include <cerrno>
#include <chrono>
#include <cstddef>
#include <cstring>
#include <limits>
#include <system_error>
#include <utility>

#ifdef __APPLE__
#include <pthread/qos.h>
#endif

#include "eden/common/utils/ProcessInfoCache.h"
#include "eden/fs/fskit/FSKitDispatcher.h"
#include "eden/fs/fskit/rpc/FSKitRpc.pb.h"
#include "eden/fs/inodes/InodeMetadata.h"
#include "eden/fs/inodes/RequestContext.h"
#include "eden/fs/takeover/TakeoverData.h"
#include "eden/fs/telemetry/EdenStats.h"

namespace facebook::eden {
namespace {

// A dispatch thread serves a request until its result is ready or pending,
// and writes the replies of pending ones later. FuseChannel uses the same
// worker count.
constexpr size_t kDispatchThreadCount = 16;
// The smallest limit on requests in flight. The extension keeps a few dozen
// requests outstanding when its background queues are full, and each request
// it timed out still counts here. Below that the reader would stop on a
// healthy extension, and a reader that has stopped reads no acknowledgement
// either.
constexpr size_t kMinimumRequestsInFlight = 80;
// Refuse peers that negotiate frames too small to carry a readdir page or an
// invalidation batch.
constexpr uint32_t kMinimumNegotiatedFrameBytes = 64 << 10;
// What a fence fails with once the session is being handed over: the
// acknowledgement it waits for goes to the channel that gets the socket.
constexpr const char* kHandedOver = "FSKit RPC session is being handed over";

// Darwin's unix-socket buffers default to 8KiB (net.local.stream.*space);
// bulk frames run up to 1MiB of raw bytes, so each would otherwise drain
// through the socket in ~8KiB producer/consumer wakeup cycles.
constexpr int kSocketBufferBytes = 1 << 20;

std::string_view opcodeName(fskit::rpc::Opcode opcode) {
  switch (opcode) {
    case fskit::rpc::Opcode::GetAttributes:
      return "fskit_getattr";
    case fskit::rpc::Opcode::SetAttributes:
      return "fskit_setattr";
    case fskit::rpc::Opcode::Lookup:
      return "fskit_lookup";
    case fskit::rpc::Opcode::VerifyRoot:
      return "fskit_verify_root";
    case fskit::rpc::Opcode::ReadDirectory:
      return "fskit_readdir";
    case fskit::rpc::Opcode::ReadLink:
      return "fskit_readlink";
    case fskit::rpc::Opcode::Read:
      return "fskit_read";
    case fskit::rpc::Opcode::Write:
      return "fskit_write";
    case fskit::rpc::Opcode::Fsync:
      return "fskit_fsync";
    case fskit::rpc::Opcode::Create:
      return "fskit_create";
    case fskit::rpc::Opcode::Mkdir:
      return "fskit_mkdir";
    case fskit::rpc::Opcode::Symlink:
      return "fskit_symlink";
    case fskit::rpc::Opcode::MakeSocket:
      return "fskit_mksock";
    case fskit::rpc::Opcode::Remove:
      return "fskit_remove";
    case fskit::rpc::Opcode::Rmdir:
      return "fskit_rmdir";
    case fskit::rpc::Opcode::Rename:
      return "fskit_rename";
    default:
      return "fskit";
  }
}

// What one extension request fetches with: the file system cause and import
// priority a FUSE or NFS request has, so a read from the view is not queued
// behind Thrift callers, and the parent directory counts walk detection
// reads.
class FSKitFetchContext : public FsObjectFetchContext {
 public:
  explicit FSKitFetchContext(fskit::rpc::Opcode opcode) : opcode_{opcode} {}

  std::optional<std::string_view> getCauseDetail() const override {
    return opcodeName(opcode_);
  }

 private:
  const fskit::rpc::Opcode opcode_;
};

// These threads sit on the synchronous path of every filesystem operation;
// Darwin schedules default-QoS threads on efficiency cores, which lengthens
// each request's wakeup chain. No-op elsewhere.
void markServiceThread() {
#ifdef __APPLE__
  pthread_set_qos_class_self_np(QOS_CLASS_USER_INITIATED, 0);
#endif
}

class QueueWaitObserver : public folly::ThreadPoolExecutor::TaskObserver {
 public:
  explicit QueueWaitObserver(EdenStatsPtr stats) : stats_{std::move(stats)} {}

  void taskDequeued(
      const folly::ThreadPoolExecutor::DequeuedTaskInfo& info) noexcept
      override {
    // TODO: make this a Duration if queue-wait percentiles are needed.
    stats_->increment(
        &FSKitStats::rpcQueueWait,
        std::chrono::duration_cast<std::chrono::microseconds>(info.waitTime)
            .count());
  }

 private:
  EdenStatsPtr stats_;
};

template <typename Message>
Message parseMessage(const std::vector<uint8_t>& payload) {
  Message message;
  if (!message.ParseFromArray(
          payload.data(), static_cast<int>(payload.size()))) {
    throw std::system_error(
        EPROTO, std::generic_category(), "invalid FSKit RPC payload");
  }
  if constexpr (requires { message.start_deadline_uptime_nanos(); }) {
    const auto deadline = message.start_deadline_uptime_nanos();
    if (deadline != 0 && clock_gettime_nsec_np(CLOCK_UPTIME_RAW) >= deadline) {
      throw std::system_error(
          ETIMEDOUT, std::generic_category(), "FSKit RPC mutation expired");
    }
  }
  return message;
}

fskit::rpc::v1::FileType fileType(mode_t mode) {
  if (S_ISDIR(mode)) {
    return fskit::rpc::v1::FILE_TYPE_DIRECTORY;
  }
  if (S_ISLNK(mode)) {
    return fskit::rpc::v1::FILE_TYPE_SYMLINK;
  }
  if (S_ISSOCK(mode)) {
    return fskit::rpc::v1::FILE_TYPE_SOCKET;
  }
  if (S_ISFIFO(mode)) {
    return fskit::rpc::v1::FILE_TYPE_FIFO;
  }
  if (S_ISBLK(mode)) {
    return fskit::rpc::v1::FILE_TYPE_BLOCK_DEVICE;
  }
  if (S_ISCHR(mode)) {
    return fskit::rpc::v1::FILE_TYPE_CHARACTER_DEVICE;
  }
  return fskit::rpc::v1::FILE_TYPE_REGULAR;
}

fskit::rpc::v1::FileType fileTypeFromDtype(uint8_t type) {
  switch (type) {
    case DT_REG:
      return fskit::rpc::v1::FILE_TYPE_REGULAR;
    case DT_DIR:
      return fskit::rpc::v1::FILE_TYPE_DIRECTORY;
    case DT_BLK:
      return fskit::rpc::v1::FILE_TYPE_BLOCK_DEVICE;
    case DT_CHR:
      return fskit::rpc::v1::FILE_TYPE_CHARACTER_DEVICE;
    case DT_LNK:
      return fskit::rpc::v1::FILE_TYPE_SYMLINK;
    case DT_SOCK:
      return fskit::rpc::v1::FILE_TYPE_SOCKET;
    case DT_FIFO:
      return fskit::rpc::v1::FILE_TYPE_FIFO;
    default:
      return fskit::rpc::v1::FILE_TYPE_UNSPECIFIED;
  }
}

void setTimestamp(
    const timespec& source,
    fskit::rpc::v1::Timestamp* destination) {
  destination->set_seconds(source.tv_sec);
  destination->set_nanoseconds(static_cast<uint32_t>(source.tv_nsec));
}

fskit::rpc::v1::Attributes makeAttributes(const struct stat& stat) {
  fskit::rpc::v1::Attributes attributes;
  attributes.set_inode(stat.st_ino);
  attributes.set_type(fileType(stat.st_mode));
  attributes.set_mode(stat.st_mode);
  attributes.set_link_count(stat.st_nlink);
  attributes.set_uid(stat.st_uid);
  attributes.set_gid(stat.st_gid);
  attributes.set_size(stat.st_size);
  attributes.set_allocated_bytes(stat.st_blocks * 512);
  setTimestamp(stat.st_atimespec, attributes.mutable_access_time());
  setTimestamp(stat.st_mtimespec, attributes.mutable_modification_time());
  setTimestamp(stat.st_ctimespec, attributes.mutable_change_time());
  return attributes;
}

size_t varintLength(size_t value) {
  size_t length = 1;
  while (value >= 0x80) {
    value >>= 7;
    ++length;
  }
  return length;
}

// Upper bounds of encoded sizes in a ReadDirectoryResponse. Each field has a
// one-byte tag. Its value is a varint of at most 10 bytes for a 64-bit field
// and 5 bytes for a 32-bit field or for the length of a name or an entry, and
// one byte for a FileType, a bool or the length of a Timestamp or an
// Attributes.
constexpr size_t kMaximumTimestampBytes = (1 + 10) + (1 + 5);
constexpr size_t kMaximumAttributesBytes =
    3 * (1 + 10) + (1 + 1) + 4 * (1 + 5) + 3 * (1 + 1 + kMaximumTimestampBytes);
static_assert(kMaximumAttributesBytes < 0x80);
// An entry apart from the bytes of its name: the tag and length of the entry,
// the inode, the tag and length of the name, the cookie and the type.
constexpr size_t kMaximumEntryBytes =
    (1 + 5) + (1 + 10) + (1 + 5) + (1 + 10) + (1 + 1);
constexpr size_t kMaximumEntryBytesWithAttributes =
    kMaximumEntryBytes + (1 + 1) + kMaximumAttributesBytes;
constexpr size_t kMaximumVerifierAndEofBytes = (1 + 10) + (1 + 1);

/**
 * Every entry is charged its upper bound, so a page that the dispatcher
 * returns within this budget fits in `maximumPayload` once it is encoded.
 */
FSKitDispatcher::ReaddirBudget readdirBudget(
    size_t maximumPayload,
    bool attributes) {
  return {
      maximumPayload - std::min(maximumPayload, kMaximumVerifierAndEofBytes),
      attributes ? kMaximumEntryBytesWithAttributes : kMaximumEntryBytes,
  };
}

// handleReadDirectory() writes its reply with the functions below, in the
// Protobuf wire format, and builds no ReadDirectoryResponse. They must follow
// Timestamp, Attributes, DirectoryEntry and ReadDirectoryResponse in
// FSKitRpc.proto, as must the upper bounds above. They write what the
// generated code serializes: the fields in the order of their numbers, a
// scalar left out when it is zero, a message that is set even when it is
// empty.
//
// Each function writes at `out` and returns the end of what it wrote. Only
// writeEntry() is given the end of the buffer. It looks at it once, for the
// most that it and the functions it calls can write, and writes nothing when
// that much room is not there.
using WireOutput = google::protobuf::io::CodedOutputStream;

// The most that each function writes. A field is a one-byte tag and a varint.
// A Timestamp and an Attributes are a tag, a length byte and their fields. An
// entry is a tag, its length, four fields apart from the bytes of the name,
// and an Attributes. Every varint counts as 10 bytes here, whatever its type,
// so these don't depend on the upper bounds above.
constexpr size_t kMaximumFieldBytes = 1 + 10;
constexpr size_t kTimestampRoom = 2 + 2 * kMaximumFieldBytes;
constexpr size_t kAttributesRoom =
    2 + 8 * kMaximumFieldBytes + 3 * kTimestampRoom;
constexpr size_t kEntryRoom =
    (1 + 10) + 4 * kMaximumFieldBytes + kAttributesRoom;

constexpr uint8_t varintTag(int field) {
  return static_cast<uint8_t>(field << 3);
}

constexpr uint8_t lengthTag(int field) {
  return static_cast<uint8_t>((field << 3) | 2);
}

// Every tag below is one byte.
static_assert(fskit::rpc::v1::Attributes::kChangeTimeFieldNumber < 16);
static_assert(fskit::rpc::v1::DirectoryEntry::kAttributesFieldNumber < 16);
static_assert(fskit::rpc::v1::ReadDirectoryResponse::kEofFieldNumber < 16);
// The length of a Timestamp and of an Attributes is one byte.
static_assert(kMaximumTimestampBytes < 0x80);

uint8_t* writeVarintField(int field, uint64_t value, uint8_t* out) {
  if (value == 0) {
    return out;
  }
  *out++ = varintTag(field);
  return WireOutput::WriteVarint64ToArray(value, out);
}

uint8_t* writeTimestamp(int field, const timespec& time, uint8_t* out) {
  using fskit::rpc::v1::Timestamp;
  *out++ = lengthTag(field);
  uint8_t* const length = out++;
  out = writeVarintField(
      Timestamp::kSecondsFieldNumber, static_cast<uint64_t>(time.tv_sec), out);
  out = writeVarintField(
      Timestamp::kNanosecondsFieldNumber,
      static_cast<uint32_t>(time.tv_nsec),
      out);
  *length = static_cast<uint8_t>(out - length - 1);
  return out;
}

/** The inode is the entry's, as in a lookup reply, and not `stat.st_ino`. */
uint8_t* writeAttributes(
    int field,
    InodeNumber inode,
    const struct stat& stat,
    uint8_t* out) {
  using fskit::rpc::v1::Attributes;
  *out++ = lengthTag(field);
  uint8_t* const length = out++;
  out = writeVarintField(Attributes::kInodeFieldNumber, inode.get(), out);
  out = writeVarintField(
      Attributes::kTypeFieldNumber,
      static_cast<uint64_t>(fileType(stat.st_mode)),
      out);
  out = writeVarintField(
      Attributes::kModeFieldNumber, static_cast<uint32_t>(stat.st_mode), out);
  out = writeVarintField(
      Attributes::kLinkCountFieldNumber,
      static_cast<uint32_t>(stat.st_nlink),
      out);
  out = writeVarintField(
      Attributes::kUidFieldNumber, static_cast<uint32_t>(stat.st_uid), out);
  out = writeVarintField(
      Attributes::kGidFieldNumber, static_cast<uint32_t>(stat.st_gid), out);
  out = writeVarintField(
      Attributes::kSizeFieldNumber, static_cast<uint64_t>(stat.st_size), out);
  out = writeVarintField(
      Attributes::kAllocatedBytesFieldNumber,
      static_cast<uint64_t>(stat.st_blocks * 512),
      out);
  out = writeTimestamp(
      Attributes::kAccessTimeFieldNumber, stat.st_atimespec, out);
  out = writeTimestamp(
      Attributes::kModificationTimeFieldNumber, stat.st_mtimespec, out);
  out = writeTimestamp(
      Attributes::kChangeTimeFieldNumber, stat.st_ctimespec, out);
  *length = static_cast<uint8_t>(out - length - 1);
  return out;
}

/**
 * Writes `entry` as one element of ReadDirectoryResponse.entries. When
 * kEntryRoom bytes and the name don't fit before `end`, it writes nothing and
 * returns `end`.
 */
uint8_t* writeEntry(
    const FSKitDispatcher::ReaddirEntry& entry,
    uint8_t* out,
    uint8_t* end) {
  using fskit::rpc::v1::DirectoryEntry;
  // Signed, so that an `out` behind `end` finds no room.
  if (end - out < static_cast<std::ptrdiff_t>(kEntryRoom + entry.name.size())) {
    return end;
  }
  *out++ =
      lengthTag(fskit::rpc::v1::ReadDirectoryResponse::kEntriesFieldNumber);
  // The body is written for a length of one byte and moved up when the length
  // takes more: an entry with attributes and a name of 12 to 28 bytes is 90 to
  // 110 bytes long.
  uint8_t* const body = out + 1;
  out = writeVarintField(
      DirectoryEntry::kInodeFieldNumber, entry.ino.get(), body);
  if (!entry.name.empty()) {
    *out++ = lengthTag(DirectoryEntry::kNameFieldNumber);
    out = WireOutput::WriteVarint64ToArray(entry.name.size(), out);
    std::memcpy(out, entry.name.data(), entry.name.size());
    out += entry.name.size();
  }
  out = writeVarintField(
      DirectoryEntry::kCookieFieldNumber,
      static_cast<uint64_t>(entry.cookie),
      out);
  out = writeVarintField(
      DirectoryEntry::kTypeFieldNumber,
      static_cast<uint64_t>(fileTypeFromDtype(entry.type)),
      out);
  if (entry.attributes) {
    out = writeAttributes(
        DirectoryEntry::kAttributesFieldNumber,
        entry.ino,
        *entry.attributes,
        out);
  }
  const auto bodySize = static_cast<size_t>(out - body);
  const auto lengthSize = varintLength(bodySize);
  if (lengthSize > 1) {
    std::memmove(body + lengthSize - 1, body, bodySize);
  }
  WireOutput::WriteVarint64ToArray(bodySize, body - 1);
  return out + lengthSize - 1;
}

/** An upper bound of the bytes writeEntry() writes for this entry. */
size_t maximumEntryBytes(const FSKitDispatcher::ReaddirEntry& entry) {
  return (entry.attributes ? kMaximumEntryBytesWithAttributes
                           : kMaximumEntryBytes) +
      entry.name.size();
}

/**
 * Writes `page` as a ReadDirectoryResponse of at most `maximumPayload` bytes.
 * Returns the buffer and the length of what it wrote.
 */
std::pair<std::unique_ptr<uint8_t[]>, size_t> encodeReaddirPage(
    const FSKitDispatcher::ReaddirRes& page,
    size_t maximumPayload) {
  using fskit::rpc::v1::ReadDirectoryResponse;
  // The verifier and the eof flag follow the entries on the wire. Their room
  // is set aside first, counted with the eof flag the page came with.
  const size_t trailerSize =
      (page.verifier != 0 ? 1 + WireOutput::VarintSize64(page.verifier) : 0) +
      (page.isEof ? 2 : 0);
  if (trailerSize > maximumPayload) {
    throw std::system_error(
        EOVERFLOW,
        std::generic_category(),
        "FSKit RPC readdir response limit is too small");
  }
  size_t bound = trailerSize;
  for (const auto& entry : page.entries) {
    bound += maximumEntryBytes(entry);
  }
  const auto capacity = std::min<size_t>(bound, maximumPayload);
  // The reply takes at most `capacity` bytes. The buffer is kEntryRoom bytes
  // longer, so that writeEntry() finds room for every entry that fits before
  // `entriesEnd`.
  auto payload =
      std::make_unique_for_overwrite<uint8_t[]>(capacity + kEntryRoom);
  uint8_t* const end = payload.get() + capacity + kEntryRoom;
  uint8_t* const entriesEnd = payload.get() + (capacity - trailerSize);
  uint8_t* out = payload.get();
  bool isEof = page.isEof;
  for (const auto& entry : page.entries) {
    uint8_t* const next = writeEntry(entry, out, end);
    if (next > entriesEnd) {
      isEof = false;
      if (out == payload.get()) {
        throw std::system_error(
            EOVERFLOW,
            std::generic_category(),
            "FSKit RPC readdir entry exceeds response limit");
      }
      break;
    }
    out = next;
  }
  out = writeVarintField(
      ReadDirectoryResponse::kVerifierFieldNumber, page.verifier, out);
  out = writeVarintField(
      ReadDirectoryResponse::kEofFieldNumber, isEof ? 1 : 0, out);
  const auto length = static_cast<size_t>(out - payload.get());
  return {std::move(payload), length};
}

InodeNumber requireInode(uint64_t inode) {
  if (inode == 0) {
    throw std::system_error(
        EINVAL, std::generic_category(), "invalid FSKit RPC inode");
  }
  return InodeNumber{inode};
}

timespec makeTimespec(const fskit::rpc::v1::Timestamp& timestamp) {
  if (timestamp.nanoseconds() >= 1'000'000'000) {
    throw std::system_error(
        EINVAL, std::generic_category(), "invalid FSKit RPC timestamp");
  }
  return timespec{
      .tv_sec = static_cast<time_t>(timestamp.seconds()),
      .tv_nsec = static_cast<long>(timestamp.nanoseconds()),
  };
}

struct FSKitRpcStopData final : FsStopData {
  explicit FSKitRpcStopData(
      std::optional<FSKitChannelData> takeoverData = std::nullopt)
      : takeoverData{std::move(takeoverData)} {}

  bool isUnmounted() override {
    return !takeoverData.has_value();
  }

  FsChannelInfo extractTakeoverInfo() override {
    if (takeoverData) {
      return std::move(*takeoverData);
    }
    return FSKitChannelData{};
  }

  std::optional<FSKitChannelData> takeoverData;
};

void writeFully(int fd, const iovec* input, size_t count) {
  folly::small_vector<iovec, 4> buffers(input, input + count);
  size_t index = 0;
  while (index < buffers.size()) {
    msghdr message{};
    message.msg_iov = &buffers[index];
    message.msg_iovlen =
        static_cast<decltype(message.msg_iovlen)>(buffers.size() - index);
#ifdef MSG_NOSIGNAL
    constexpr int flags = MSG_NOSIGNAL;
#else
    constexpr int flags = 0;
#endif
    const auto result = ::sendmsg(fd, &message, flags);
    if (result < 0) {
      if (errno == EINTR) {
        continue;
      }
      if (errno == EAGAIN || errno == EWOULDBLOCK) {
        throw std::system_error(
            ETIMEDOUT,
            std::generic_category(),
            "FSKit RPC peer stopped reading");
      }
      folly::throwSystemError("writing FSKit RPC socket");
    }
    size_t written = static_cast<size_t>(result);
    while (index < buffers.size() && written >= buffers[index].iov_len) {
      written -= buffers[index].iov_len;
      ++index;
    }
    if (index < buffers.size() && written != 0) {
      buffers[index].iov_base =
          static_cast<uint8_t*>(buffers[index].iov_base) + written;
      buffers[index].iov_len -= written;
    }
  }
}

// SO_SNDTIMEO bounds each sendmsg() call, so a slow peer that keeps draining
// never trips it; only a peer that makes no progress for the whole timeout
// does.
//
// A zero timeout is set as well. A socket that arrives in a takeover still has
// the deadline of the daemon that gave it away, and zero clears it.
void setSendTimeout(int fd, std::chrono::nanoseconds timeout) {
  const auto value = folly::to<struct timeval>(timeout);
  if (setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &value, sizeof(value)) != 0) {
    XLOGF(
        WARN,
        "Failed to set the FSKit RPC send deadline: {}",
        std::error_code{errno, std::generic_category()}.message());
  }
}

// The operations whose handler returns a Reply for finishRequest().
bool returnsReply(fskit::rpc::Opcode opcode) {
  switch (opcode) {
    case fskit::rpc::Opcode::GetAttributes:
    case fskit::rpc::Opcode::SetAttributes:
    case fskit::rpc::Opcode::Lookup:
    case fskit::rpc::Opcode::VerifyRoot:
    case fskit::rpc::Opcode::ReadDirectory:
    case fskit::rpc::Opcode::ReadLink:
    case fskit::rpc::Opcode::Read:
    case fskit::rpc::Opcode::Write:
    case fskit::rpc::Opcode::Fsync:
    case fskit::rpc::Opcode::Create:
    case fskit::rpc::Opcode::Mkdir:
    case fskit::rpc::Opcode::Symlink:
    case fskit::rpc::Opcode::MakeSocket:
    case fskit::rpc::Opcode::Remove:
    case fskit::rpc::Opcode::Rmdir:
    case fskit::rpc::Opcode::Rename:
      return true;
    default:
      return false;
  }
}

// The errno a failed request is answered with.
uint32_t replyError(const folly::exception_wrapper& error) {
  if (const auto* systemError = error.get_exception<std::system_error>()) {
    return static_cast<uint32_t>(systemError->code().value());
  }
  if (error.is_compatible_with<PathComponentNotUtf8>()) {
    return EILSEQ;
  }
  XLOGF(WARN, "FSKit RPC request failed: {}", error.what());
  return EIO;
}

} // namespace

/**
 * Reads the session socket for the session thread. One receive takes whatever
 * the socket holds, so a frame that has arrived in full costs one receive.
 *
 * This never sleeps in a receive. It waits in kevent() and receives with
 * MSG_DONTWAIT, because on macOS a blocking read() that enters the kernel
 * during a shutdown() of the socket or of its peer can miss the wake-up and
 * stay blocked.
 */
class FSKitRpcChannel::SessionReader {
 public:
  /**
   * `unread` holds the bytes that the previous reader of this socket received
   * and did not read. A daemon with a larger buffer could leave more than this
   * one holds, so more is refused.
   */
  SessionReader(int fd, std::vector<uint8_t> unread) : fd_{fd} {
    if (unread.size() > buffer_.size()) {
      throw std::system_error(
          EPROTONOSUPPORT,
          std::generic_category(),
          "too many unread bytes in the FSKit RPC takeover state");
    }
    const int queue = ::kqueue();
    folly::checkUnixError(queue, "creating FSKit RPC kqueue");
    queue_ = folly::File{queue, /*ownsFd=*/true};
    std::array<struct kevent, 2> changes;
    EV_SET(&changes[0], fd_, EVFILT_READ, EV_ADD, 0, 0, nullptr);
    // Without EV_CLEAR the interrupt's event stays triggered. A wait that
    // returns it and then receives a frame finds it again at the next wait.
    EV_SET(&changes[1], kInterruptEvent, EVFILT_USER, EV_ADD, 0, 0, nullptr);
    while (
        ::kevent(
            queue_.fd(), changes.data(), changes.size(), nullptr, 0, nullptr) <
        0) {
      if (errno != EINTR) {
        folly::throwSystemError("registering FSKit RPC socket");
      }
    }
    std::copy(unread.begin(), unread.end(), buffer_.begin());
    end_ = unread.size();
  }

  /**
   * Makes the read of the next frame's first bytes return false, whatever the
   * buffer and the socket hold. Any thread may call this. A frame that has
   * started is still read in full. The bytes after it stay in the buffer for
   * takeBufferedBytes().
   */
  void interrupt() {
    interruptRequested_.store(true, std::memory_order_release);
    triggerInterruptEvent();
  }

  /** Whether a read returned false for interrupt(), not at the stream's end. */
  bool interrupted() const {
    return interrupted_;
  }

  /** Takes the bytes that were received and that no read has taken. */
  std::vector<uint8_t> takeBufferedBytes() {
    std::vector<uint8_t> bytes(
        buffer_.begin() + begin_, buffer_.begin() + end_);
    begin_ = end_;
    return bytes;
  }

  /**
   * Fills `bytes`. `frameStart` says that these are the first bytes of a
   * frame. The stream may end only there, and then this returns false, as it
   * does there after interrupt().
   */
  bool readFully(std::span<uint8_t> bytes, bool frameStart) {
    if (frameStart) {
      starved_ = false;
    }
    size_t offset = 0;
    while (offset < bytes.size()) {
      const bool betweenFrames = frameStart && offset == 0;
      // Looked at again after a receive here, which can bring bytes that
      // arrived with the interrupt.
      if (betweenFrames &&
          interruptRequested_.load(std::memory_order_acquire)) {
        takeInterrupt();
        return false;
      }
      if (begin_ == end_) {
        // Between frames the socket is usually empty, and inside a frame the
        // rest is usually there. Once a receive inside a frame found nothing,
        // the peer is slower than this thread, and the rest of that frame
        // waits first too.
        //
        // TODO: receive first here while frame starts keep finding bytes in
        // the socket. With Writes queued that saved 5 to 6% of this thread's
        // instructions. With one request at a time a receive-first rule costs
        // one more system call per request, so how often a frame start finds
        // bytes under a real workload decides it.
        const bool waitFirst = betweenFrames || starved_;
        const auto wanted = bytes.size() - offset;
        // A remainder as large as the buffer goes straight to its
        // destination.
        const bool direct = wanted >= buffer_.size();
        const auto received = direct
            ? receiveSome(
                  bytes.data() + offset, wanted, waitFirst, betweenFrames)
            : receiveSome(
                  buffer_.data(), buffer_.size(), waitFirst, betweenFrames);
        if (received == 0) {
          if (betweenFrames) {
            return false;
          }
          throw std::system_error(
              ECONNRESET,
              std::generic_category(),
              "FSKit RPC peer closed a partial frame");
        }
        if (direct) {
          offset += received;
          continue;
        }
        begin_ = 0;
        end_ = received;
        continue;
      }
      const auto count = std::min(bytes.size() - offset, end_ - begin_);
      std::memcpy(bytes.data() + offset, buffer_.data() + begin_, count);
      begin_ += count;
      offset += count;
    }
    return true;
  }

  /** How many bytes were received that no read has taken. */
  size_t bufferedBytes() const {
    return end_ - begin_;
  }

 private:
  void waitUntilReadable() {
    struct kevent event;
    while (::kevent(queue_.fd(), nullptr, 0, &event, 1, nullptr) < 0) {
      if (errno != EINTR) {
        folly::throwSystemError("waiting on FSKit RPC kqueue");
      }
    }
  }

  /**
   * Waits for the socket alone, while the interrupt's event would end every
   * wait on the kqueue at once.
   */
  void waitUntilSocketReadable() {
    pollfd descriptor{.fd = fd_, .events = POLLIN, .revents = 0};
    while (::poll(&descriptor, 1, -1) < 0) {
      if (errno != EINTR) {
        folly::throwSystemError("waiting on FSKit RPC socket");
      }
    }
  }

  void triggerInterruptEvent() {
    struct kevent change;
    EV_SET(&change, kInterruptEvent, EVFILT_USER, 0, NOTE_TRIGGER, 0, nullptr);
    while (::kevent(queue_.fd(), &change, 1, nullptr, 0, nullptr) < 0) {
      if (errno != EINTR) {
        XLOGF(
            ERR,
            "Failed to interrupt the FSKit RPC reader: {}",
            std::error_code{errno, std::generic_category()}.message());
        return;
      }
    }
  }

  /** The read that stops for interrupt() is the reader's last. */
  void takeInterrupt() {
    interrupted_ = true;
  }

  /**
   * Receives at least one byte, or returns 0 at the end of the stream, and
   * between frames after interrupt(). Waits before the first receive when
   * `waitFirst` is set, and after every receive that found nothing.
   */
  size_t
  receiveSome(uint8_t* data, size_t size, bool waitFirst, bool betweenFrames) {
    for (;;) {
      if (waitFirst) {
        waitUntilReadable();
      }
      const auto result = ::recv(fd_, data, size, MSG_DONTWAIT);
      if (result >= 0) {
        return static_cast<size_t>(result);
      }
      if (errno == EAGAIN || errno == EWOULDBLOCK) {
        if (interruptRequested_.load(std::memory_order_acquire)) {
          if (betweenFrames) {
            takeInterrupt();
            return 0;
          }
          // The rest of this frame comes first.
          waitUntilSocketReadable();
          waitFirst = false;
          continue;
        }
        starved_ = true;
        waitFirst = true;
        continue;
      }
      if (errno != EINTR) {
        folly::throwSystemError("reading FSKit RPC socket");
      }
    }
  }

  static constexpr uintptr_t kInterruptEvent = 1;

  int fd_;
  // A kqueue that keeps its EVFILT_READ registration for the socket, where
  // poll() sets one up on every call. It also holds the EVFILT_USER event
  // that interrupt() triggers.
  folly::File queue_;
  size_t begin_{0};
  size_t end_{0};
  bool starved_{false};
  std::atomic<bool> interruptRequested_{false};
  bool interrupted_{false};
  std::array<uint8_t, 16 << 10> buffer_;
};

FSKitRpcChannel::FSKitRpcChannel(
    folly::File socket,
    std::unique_ptr<FSKitDispatcher> dispatcher,
    std::shared_ptr<ProcessInfoCache> processInfoCache,
    std::chrono::nanoseconds peerTimeout,
    size_t maximumInFlightRequests,
    std::optional<TakeoverState> takeoverState)
    : socket_{std::move(socket)},
      dispatcher_{std::move(dispatcher)},
      processAccessLog_{
          std::make_shared<ProcessAccessLog>(std::move(processInfoCache))},
      peerTimeout_{peerTimeout},
      takeoverState_{std::move(takeoverState)} {
  // FSKit always has a limit: the dispatch queue is unbounded, so nothing
  // else bounds the requests that were read and not answered. The session
  // end also waits for those requests.
  maximumRequestsInFlight_ =
      std::max(maximumInFlightRequests, kMinimumRequestsInFlight);
#ifdef SO_NOSIGPIPE
  int enabled = 1;
  setsockopt(socket_.fd(), SOL_SOCKET, SO_NOSIGPIPE, &enabled, sizeof(enabled));
#endif
  // Best effort; the protocol tolerates any buffer size.
  int bufferBytes = kSocketBufferBytes;
  setsockopt(
      socket_.fd(), SOL_SOCKET, SO_SNDBUF, &bufferBytes, sizeof(bufferBytes));
  setsockopt(
      socket_.fd(), SOL_SOCKET, SO_RCVBUF, &bufferBytes, sizeof(bufferBytes));
  setSendTimeout(socket_.fd(), peerTimeout_);
}

FSKitRpcChannel::~FSKitRpcChannel() {
  requestStop();
  {
    std::lock_guard<std::mutex> guard{invalidationFlushMutex_};
    invalidationFlushStop_ = true;
  }
  invalidationFlushCv_.notify_one();
  invalidationDeadlineCv_.notify_one();
  if (invalidationDeadlineThread_.joinable()) {
    invalidationDeadlineThread_.join();
  }
  if (invalidationFlushThread_.joinable()) {
    invalidationFlushThread_.join();
  }
  if (sessionThread_.joinable()) {
    sessionThread_.join();
  }
}

void FSKitRpcChannel::destroy() {
  delete this;
}

const char* FSKitRpcChannel::getName() const {
  return "fskit";
}

folly::Future<FsChannel::StopFuture> FSKitRpcChannel::initialize() {
  try {
    // Before the threads start: the session thread reads through it, and
    // takeoverStop() interrupts it.
    reader_ = std::make_unique<SessionReader>(
        socket_.fd(),
        takeoverState_ ? std::move(takeoverState_->unreadBytes)
                       : std::vector<uint8_t>{});
  } catch (const std::exception&) {
    return folly::makeFuture<StopFuture>(
        folly::exception_wrapper{std::current_exception()});
  }
  if (takeoverState_) {
    const auto version = takeoverState_->protocolVersion;
    const auto features = takeoverState_->features;
    const auto& limits = takeoverState_->limits;
    // The extension sends frames, reads and writes up to the limits it agreed
    // at Hello, so a daemon with smaller maxima can't serve the session.
    if (version != fskit::rpc::kProtocolVersion ||
        limits.frameBytes > fskit::rpc::kMaximumFrameBytes ||
        limits.readBytes > fskit::rpc::kMaximumReadBytes ||
        limits.writeBytes > fskit::rpc::kMaximumWriteBytes) {
      return folly::makeFuture<StopFuture>(std::system_error(
          EPROTONOSUPPORT,
          std::generic_category(),
          "unsupported FSKit RPC takeover state"));
    }
    helloComplete_.store(true, std::memory_order_release);
    negotiatedFrameBytes_.store(limits.frameBytes, std::memory_order_release);
    negotiatedReadBytes_.store(limits.readBytes, std::memory_order_release);
    negotiatedWriteBytes_.store(limits.writeBytes, std::memory_order_release);
    negotiatedFeatures_.store(features, std::memory_order_release);
    const auto& sequences = takeoverState_->invalidationSequences;
    {
      auto state = invalidations_.wlock();
      state->nextSequence = sequences.next;
      state->lastSentSequence = sequences.lastSent;
      state->highestAcknowledgedSequence = sequences.acknowledged;
    }
    XLOGF(
        INFO,
        "FSKit RPC session resumed with {} unread bytes; invalidations: next "
        "{}, last sent {}, acknowledged {}",
        reader_->bufferedBytes(),
        sequences.next,
        sequences.lastSent,
        sequences.acknowledged);
  }
  dispatchPool_ = std::make_unique<folly::CPUThreadPoolExecutor>(
      kDispatchThreadCount,
      folly::CPUThreadPoolExecutor::makeLifoSemQueue(),
      std::make_shared<folly::InitThreadFactory>(
          std::make_shared<folly::NamedThreadFactory>("FSKitRpcDispatch"),
          [] { markServiceThread(); }));
  if (dispatcher_) {
    dispatchPool_->addTaskObserver(
        std::make_unique<QueueWaitObserver>(dispatcher_->getStats().copy()));
  }
  invalidationFlushThread_ = std::thread([this] {
    markServiceThread();
    invalidationFlushLoop();
  });
  if (peerTimeout_ != std::chrono::nanoseconds::zero()) {
    invalidationDeadlineThread_ = std::thread([this] {
      markServiceThread();
      invalidationDeadlineLoop();
    });
  }
  sessionThread_ = std::thread([this] {
    markServiceThread();
    processSession();
  });
  return folly::makeFuture<StopFuture>(stopPromise_.getSemiFuture());
}

folly::SemiFuture<folly::Unit> FSKitRpcChannel::unmount(
    UnmountOptions /*options*/) {
  requestStop();
  return folly::makeSemiFuture();
}

bool FSKitRpcChannel::takeoverStop() {
  if (!canTakeover(TakeoverCapabilities::FSKIT)) {
    return false;
  }
  if (takeoverRequested_.exchange(true, std::memory_order_acq_rel)) {
    return true;
  }
  // The session thread stops reading before the next frame and hands the
  // session over once the requests it read have finished. The extension is
  // not told.
  reader_->interrupt();
  return true;
}

bool FSKitRpcChannel::canTakeover(uint64_t protocolCapabilities) const {
  return helloComplete_.load(std::memory_order_acquire) &&
      (negotiatedFeatures_.load(std::memory_order_acquire) &
       fskit::rpc::kFeatureMutationDeadlines) != 0 &&
      (protocolCapabilities & TakeoverCapabilities::FSKIT) != 0;
}

void FSKitRpcChannel::InFlightFinished::operator()(
    FSKitRpcChannel* channel) const noexcept {
  channel->requestsInFlight_.fetch_sub(1, std::memory_order_seq_cst);
  if (channel->inFlightWaiter_.load(std::memory_order_seq_cst)) {
    std::lock_guard guard{channel->inFlightMutex_};
    channel->inFlightCondition_.notify_one();
  }
}

/**
 * Returns once at most `count` requests are in flight. A request that
 * finishes after the check below has seen the count sees the flag, because
 * all four operations are sequentially consistent, and wakes this thread.
 */
void FSKitRpcChannel::waitForRequestsInFlight(size_t count) {
  inFlightWaiter_.store(true, std::memory_order_seq_cst);
  std::unique_lock lock{inFlightMutex_};
  inFlightCondition_.wait(lock, [&] {
    return requestsInFlight_.load(std::memory_order_seq_cst) <= count;
  });
  inFlightWaiter_.store(false, std::memory_order_relaxed);
}

const std::shared_ptr<ProcessAccessLog>&
FSKitRpcChannel::getProcessAccessLog() {
  return processAccessLog_;
}

ImmediateFuture<folly::Unit> FSKitRpcChannel::waitForPendingWrites() {
  return folly::unit;
}

folly::coro::now_task<folly::Unit> FSKitRpcChannel::co_waitForPendingWrites() {
  co_return folly::unit;
}

ImmediateFuture<folly::Unit> FSKitRpcChannel::completeInvalidations() {
  auto result = folly::Future<folly::Unit>::makeEmpty();
  {
    auto state = invalidations_.wlock();
    if (state->stopped) {
      return folly::Try<folly::Unit>{std::system_error(
          EIO, std::generic_category(), "FSKit RPC session stopped")};
    }
    // The flush thread still sends what is queued.
    if (state->fencesClosed) {
      return folly::Try<folly::Unit>{
          std::system_error(EIO, std::generic_category(), kHandedOver)};
    }
    const auto sequence = state->nextSequence - 1;
    if (state->highestAcknowledgedSequence >= sequence) {
      return folly::unit;
    }
    folly::Promise<folly::Unit> promise;
    result = promise.getFuture();
    state->waiters.push_back(
        InvalidationWaiter{
            .sequence = sequence,
            .deadline = std::chrono::steady_clock::now() + peerTimeout_,
            .promise = std::move(promise),
        });
  }
  wakeInvalidationFlush();
  invalidationDeadlineCv_.notify_one();
  return result;
}

folly::coro::now_task<folly::Unit> FSKitRpcChannel::co_completeInvalidations() {
  co_await std::move(completeInvalidations()).semi();
  co_return folly::unit;
}

void FSKitRpcChannel::invalidateInode(
    InodeNumber ino,
    int64_t off,
    int64_t len) {
  {
    auto state = invalidations_.wlock();
    if (state->stopped) {
      return;
    }
    state->pending.push_back(
        Invalidation{state->nextSequence++, ino, off, len, std::nullopt});
  }
  wakeInvalidationFlush();
}

void FSKitRpcChannel::invalidateEntry(
    InodeNumber parent,
    PathComponentPiece name) {
  {
    auto state = invalidations_.wlock();
    if (state->stopped) {
      return;
    }
    state->pending.push_back(
        Invalidation{state->nextSequence++, parent, 0, 0, PathComponent{name}});
  }
  wakeInvalidationFlush();
}

void FSKitRpcChannel::wakeInvalidationFlush() {
  {
    std::lock_guard<std::mutex> guard{invalidationFlushMutex_};
    invalidationFlushWake_ = true;
  }
  invalidationFlushCv_.notify_one();
}

/**
 * Deliver queued invalidations promptly instead of only at
 * completeInvalidations() fences: the extension trusts its caches between
 * pushes, so delivery latency is its staleness window. Runs on a dedicated
 * thread because callers hold inode locks and the dispatch pool may
 * be saturated by blocked requests.
 */
void FSKitRpcChannel::invalidationFlushLoop() {
  std::unique_lock<std::mutex> lock{invalidationFlushMutex_};
  while (!invalidationFlushStop_) {
    invalidationFlushCv_.wait(lock, [this] {
      return invalidationFlushWake_ || invalidationFlushStop_;
    });
    if (invalidationFlushStop_) {
      return;
    }
    invalidationFlushWake_ = false;
    lock.unlock();
    flushPendingInvalidations();
    lock.lock();
  }
}

// A slow reader can keep a send making progress past the fence deadline.
// The thread that can interrupt that send must never wait for the writer.
void FSKitRpcChannel::invalidationDeadlineLoop() {
  std::unique_lock lock{invalidationFlushMutex_};
  while (!invalidationFlushStop_) {
    const auto deadline = nextAcknowledgementDeadline();
    if (!deadline) {
      invalidationDeadlineCv_.wait(lock);
    } else if (
        invalidationDeadlineCv_.wait_until(lock, *deadline) ==
        std::cv_status::timeout) {
      lock.unlock();
      failExpiredAcknowledgements();
      lock.lock();
    }
  }
}

std::optional<std::chrono::steady_clock::time_point>
FSKitRpcChannel::nextAcknowledgementDeadline() const {
  if (peerTimeout_ == std::chrono::nanoseconds::zero()) {
    return std::nullopt;
  }
  const auto state = invalidations_.rlock();
  if (state->waiters.empty()) {
    return std::nullopt;
  }
  // Waiters share one timeout and are acknowledged in sequence order, so the
  // oldest expires first.
  return state->waiters.front().deadline;
}

void FSKitRpcChannel::failExpiredAcknowledgements() {
  const auto deadline = nextAcknowledgementDeadline();
  if (!deadline || *deadline > std::chrono::steady_clock::now()) {
    return;
  }
  // The session thread may have acknowledged that fence since, so
  // failInvalidations() looks at the oldest fence again. The fences fail
  // before requestStop() so that they report the timeout rather than the EIO
  // of the session teardown that it starts. A queue that was stopped elsewhere
  // is left to whoever stopped it, socket included.
  if (!failInvalidations(ETIMEDOUT, /*onlyExpired=*/true)) {
    return;
  }
  XLOGF(
      WARN,
      "FSKit RPC peer did not acknowledge invalidations within {}ms; "
      "disconnecting",
      std::chrono::duration_cast<std::chrono::milliseconds>(peerTimeout_)
          .count());
  requestStop();
}

void FSKitRpcChannel::flushPendingInvalidations() {
  std::lock_guard sendGuard{invalidationSendMutex_};
  std::vector<Invalidation> pending;
  {
    auto state = invalidations_.wlock();
    if (state->stopped || state->pending.empty()) {
      return;
    }
    // Hold notifications until Hello negotiates acks. An explicit fence on
    // a peer without acks still fails the send and stops the session.
    if (state->waiters.empty() &&
        (negotiatedFeatures_.load(std::memory_order_acquire) &
         fskit::rpc::kFeatureInvalidationAcks) == 0) {
      return;
    }
    pending.swap(state->pending);
    state->lastSentSequence = pending.back().sequence;
  }
  try {
    sendInvalidationBatch(std::move(pending));
  } catch (...) {
    requestStop();
    failInvalidations();
  }
}

void FSKitRpcChannel::processSession() {
  try {
    while (!stopRequested_.load(std::memory_order_acquire)) {
      std::array<uint8_t, fskit::rpc::kFrameHeaderSize> headerBytes;
      if (!reader_->readFully(headerBytes, true)) {
        break;
      }
      const auto decoded = fskit::rpc::decodeFrameHeader(headerBytes);
      const bool isOneWayReclaim = decoded.hasValue &&
          decoded.header.opcode == fskit::rpc::Opcode::Reclaim &&
          decoded.header.requestId == 0;
      const bool isAcknowledgement = decoded.hasValue &&
          decoded.header.kind == fskit::rpc::FrameKind::Acknowledgement &&
          decoded.header.opcode == fskit::rpc::Opcode::InvalidationAck &&
          decoded.header.requestId == 0;
      if (!decoded.hasValue ||
          (!isAcknowledgement &&
           decoded.header.kind != fskit::rpc::FrameKind::Request) ||
          (!isAcknowledgement && decoded.header.requestId == 0 &&
           !isOneWayReclaim) ||
          decoded.header.error != 0) {
        throw std::system_error(
            EPROTO, std::generic_category(), "invalid FSKit RPC frame");
      }
      Request request{
          .header = decoded.header,
          .payload = std::vector<uint8_t>(decoded.header.payloadLength),
          .raw = {},
      };
      if (!request.payload.empty()) {
        reader_->readFully(request.payload, false);
      }
      if (decoded.header.rawLength != 0) {
        if (decoded.header.kind != fskit::rpc::FrameKind::Request ||
            decoded.header.opcode != fskit::rpc::Opcode::Write) {
          throw std::system_error(
              EPROTO,
              std::generic_category(),
              "unexpected raw bytes on FSKit RPC frame");
        }
        request.raw.resize(decoded.header.rawLength);
        reader_->readFully(request.raw, false);
      }
      // These run on this thread and don't count against the request limit.
      // On the dispatch pool they would wait behind unrelated slow requests.
      // They are mostly in-memory work, but a reclaim that returns the last
      // reference to an unlinked inode can destroy the inode and remove its
      // overlay data. The overlay does that on its background thread unless
      // that thread's queue is full (4,096 entries) or
      // `overlay:background-inode-removal` is off, and then on this thread.
      //
      // TODO: keep that inline removal off this thread. After a mass delete of
      // written files, final reclaims can arrive faster than the overlay's
      // thread removes files. Past 4,096 queued removals each reclaim then
      // removes its file here (266 us each, and another request waited 2 s
      // behind 20,000 of them). Running the reclaim on the dispatch pool does
      // not end the stall and slows the common case. Queueing the removal
      // without a bound ends it.
      if (isAcknowledgement || isOneWayReclaim) {
        dispatchRequest(std::move(request));
        continue;
      }
      const auto inFlight =
          requestsInFlight_.fetch_add(1, std::memory_order_acq_rel);
      request.inFlight.reset(this);
      if (inFlight >= maximumRequestsInFlight_) {
        // At the limit this reader stops reading. Frames behind it, writes
        // and acknowledgements included, are unread until a request
        // finishes.
        dispatcher_->getStats()->increment(&FSKitStats::rpcInflightLimitWaits);
        XLOGF_EVERY_MS(
            WARN,
            60000,
            "FSKit RPC reader is waiting: {} requests are in flight",
            maximumRequestsInFlight_);
        waitForRequestsInFlight(maximumRequestsInFlight_);
      }
      dispatchPool_->add(
          [this,
           request = std::make_unique<Request>(std::move(request))]() mutable {
            serveRequest(std::move(request));
          });
    }
  } catch (const std::exception& error) {
    if (!stopRequested_.load(std::memory_order_acquire)) {
      XLOGF(WARN, "FSKit RPC session failed: {}", error.what());
    }
  }

  // takeoverStop() stopped the reader before a frame: the session moves to
  // the channel that gets the socket, with what the reader holds. A peer that
  // has gone has nothing to keep.
  const bool handingOver =
      reader_->interrupted() && !stopRequested_.load(std::memory_order_acquire);
  if (handingOver) {
    closeFences();
  } else {
    requestStop();
    // The peer can't acknowledge anything anymore, and the wait below can
    // last as long as a request that waits on a fetch. Failing here also
    // stops the queue, so a request that is still running queues nothing and
    // its fence fails at once.
    failInvalidations();
  }
  // A request that is still queued here could go pending while the pool is
  // joined, when the pool no longer hands out keep-alive tokens. So the
  // requests go first, on every path: after a takeover too, so that none
  // queues an invalidation after the queue stops below or writes on a socket
  // that has moved.
  waitForRequests();
  dispatchPool_->join();
  dispatchPool_.reset();
  std::optional<FSKitInvalidationSequences> handOver;
  if (handingOver) {
    handOver = stopInvalidationsForHandOver();
    if (!handOver) {
      requestStop();
    }
  }
  finishSession(handOver);
}

/**
 * Returns once no request is left. Each one counts in requestsInFlight_ from
 * the read of its frame until it is destroyed, and only this thread reads
 * frames.
 */
void FSKitRpcChannel::waitForRequests() {
  const auto inFlight = requestsInFlight_.load(std::memory_order_acquire);
  if (inFlight == 0) {
    return;
  }
  XLOGF(
      INFO, "FSKit RPC session is waiting for {} requests to finish", inFlight);
  waitForRequestsInFlight(0);
}

void FSKitRpcChannel::serveRequest(std::unique_ptr<Request> request) {
  if (!returnsReply(request->header.opcode)) {
    try {
      dispatchRequest(std::move(*request));
    } catch (const std::exception& error) {
      if (!stopRequested_.load(std::memory_order_acquire)) {
        XLOGF(WARN, "FSKit RPC dispatch failed: {}", error.what());
      }
      requestStop();
    }
    return;
  }
  auto reply = makeImmediateFutureWith([&] {
    request->context = makeRefPtr<FSKitFetchContext>(request->header.opcode);
    return handleOperation(*request);
  });
  const bool ready = reply.isReady();
  if (dispatcher_) {
    dispatcher_->getStats()->increment(
        ready ? &FSKitStats::rpcDispatchImmediate
              : &FSKitStats::rpcDispatchDeferred);
  }
  if (ready) {
    finishRequest(*request, std::move(reply).getTry());
    return;
  }
  // The rest of the handler and the reply run on the dispatch pool and not
  // on the thread that completes the fetch: the reply write can block on
  // the peer.
  // TODO: a small executor before the pool if the rig shows these tasks matter.
  folly::futures::detachOn(
      dispatchPool_.get(),
      std::move(reply).semi().defer(
          [this, request = std::move(request)](folly::Try<Reply>&& result) {
            finishRequest(*request, std::move(result));
          }));
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleOperation(
    Request& request) {
  if (!helloComplete_.load(std::memory_order_acquire) || !dispatcher_) {
    return Reply{.error = EOPNOTSUPP};
  }
  switch (request.header.opcode) {
    case fskit::rpc::Opcode::GetAttributes:
      return handleGetAttributes(request);
    case fskit::rpc::Opcode::SetAttributes:
      return handleSetAttributes(request);
    case fskit::rpc::Opcode::Lookup:
      return handleLookup(request);
    case fskit::rpc::Opcode::VerifyRoot:
      return handleVerifyRoot(request);
    case fskit::rpc::Opcode::ReadDirectory:
      return handleReadDirectory(request);
    case fskit::rpc::Opcode::ReadLink:
      return handleReadLink(request);
    case fskit::rpc::Opcode::Read:
      return handleRead(request);
    case fskit::rpc::Opcode::Write:
      return handleWrite(request);
    case fskit::rpc::Opcode::Fsync:
      return handleFsync(request);
    case fskit::rpc::Opcode::Create:
      return handleCreate(request);
    case fskit::rpc::Opcode::Mkdir:
      return handleMkdir(request);
    case fskit::rpc::Opcode::Symlink:
      return handleSymlink(request);
    case fskit::rpc::Opcode::MakeSocket:
      return handleMakeSocket(request);
    case fskit::rpc::Opcode::Remove:
      return handleRemove(request, false);
    case fskit::rpc::Opcode::Rmdir:
      return handleRemove(request, true);
    case fskit::rpc::Opcode::Rename:
      return handleRename(request);
    default:
      return Reply{.error = EOPNOTSUPP};
  }
}

void FSKitRpcChannel::finishRequest(
    const Request& request,
    folly::Try<Reply> result) noexcept {
  Reply reply;
  if (result.hasValue()) {
    reply = std::move(result).value();
  } else {
    reply.error = replyError(result.exception());
  }
  if (!stopRequested_.load(std::memory_order_acquire)) {
    std::string_view payload{reply.payload};
    if (reply.encoded) {
      payload = {
          reinterpret_cast<const char*>(reply.encoded.get()),
          reply.encodedLength};
    }
    try {
      sendResponse(request.header, payload, reply.error, reply.raw.get());
      return;
    } catch (const std::exception& error) {
      XLOGF(
          DBG2,
          "FSKit RPC reply to request {} was not sent: {}",
          request.header.requestId,
          error.what());
      // writeFrame() stops the session when a write fails. Whatever else
      // leaves a request without a reply must stop it too.
      requestStop();
    }
  } else if (reply.error != 0) {
    XLOGF(
        DBG2,
        "FSKit RPC request {} failed with errno {} after the session stopped",
        request.header.requestId,
        reply.error);
  }
  if (reply.reference) {
    dispatcher_->reclaim(*reply.reference, 1);
  }
}

void FSKitRpcChannel::dispatchRequest(Request request) {
  try {
    if (request.header.kind == fskit::rpc::FrameKind::Acknowledgement) {
      handleInvalidationAck(request);
      return;
    }
    switch (request.header.opcode) {
      case fskit::rpc::Opcode::Hello:
        handleHello(request);
        return;
      case fskit::rpc::Opcode::Ping:
        handlePing(request);
        return;
      case fskit::rpc::Opcode::Reclaim:
        handleReclaim(request);
        return;
      default:
        sendResponse(request.header, {}, EOPNOTSUPP);
        return;
    }
  } catch (const std::system_error& error) {
    if (request.header.requestId == 0) {
      XLOGF(
          WARN,
          "FSKit RPC one-way frame failed, stopping the session: {}",
          error.what());
      requestStop();
      return;
    }
    sendResponse(
        request.header, {}, static_cast<uint32_t>(error.code().value()));
  } catch (const std::exception& error) {
    XLOGF(WARN, "FSKit RPC request failed: {}", error.what());
    if (request.header.requestId == 0) {
      requestStop();
      return;
    }
    sendResponse(request.header, {}, EIO);
  }
}

void FSKitRpcChannel::handleHello(const Request& request) {
  fskit::rpc::v1::HelloRequest hello;
  if (!hello.ParseFromArray(
          request.payload.data(), static_cast<int>(request.payload.size())) ||
      hello.minimum_version() > fskit::rpc::kProtocolVersion ||
      hello.maximum_version() < fskit::rpc::kProtocolVersion ||
      hello.maximum_frame_bytes() < kMinimumNegotiatedFrameBytes ||
      hello.maximum_read_bytes() == 0 || hello.maximum_write_bytes() == 0) {
    sendResponse(request.header, {}, EPROTO);
    return;
  }

  bool expected = false;
  if (!helloComplete_.compare_exchange_strong(expected, true)) {
    sendResponse(request.header, {}, EALREADY);
    return;
  }

  const auto frameBytes =
      std::min(hello.maximum_frame_bytes(), fskit::rpc::kMaximumFrameBytes);
  const auto readBytes =
      std::min(hello.maximum_read_bytes(), fskit::rpc::kMaximumReadBytes);
  const auto writeBytes =
      std::min(hello.maximum_write_bytes(), fskit::rpc::kMaximumWriteBytes);
  negotiatedFrameBytes_.store(frameBytes, std::memory_order_release);
  negotiatedReadBytes_.store(readBytes, std::memory_order_release);
  negotiatedWriteBytes_.store(writeBytes, std::memory_order_release);

  fskit::rpc::v1::HelloResponse response;
  response.set_version(fskit::rpc::kProtocolVersion);
  const auto features = hello.features() &
      (fskit::rpc::kFeatureInvalidationAcks |
       fskit::rpc::kFeatureMutationDeadlines);
  response.set_features(features);
  response.set_maximum_frame_bytes(frameBytes);
  response.set_maximum_read_bytes(readBytes);
  response.set_maximum_write_bytes(writeBytes);
  {
    // Batches are sent from this store on. Every invalidation batch takes
    // this mutex before it is written, so none is written ahead of the Hello
    // response.
    std::lock_guard sendGuard{invalidationSendMutex_};
    negotiatedFeatures_.store(features, std::memory_order_release);
    sendResponse(request.header, response.SerializeAsString());
  }
}

void FSKitRpcChannel::handlePing(const Request& request) {
  if (!helloComplete_.load(std::memory_order_acquire)) {
    sendResponse(request.header, {}, EPROTO);
    return;
  }
  fskit::rpc::v1::PingRequest ping;
  if (!ping.ParseFromArray(
          request.payload.data(), static_cast<int>(request.payload.size()))) {
    sendResponse(request.header, {}, EPROTO);
    return;
  }
  sendResponse(request.header, {});
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleGetAttributes(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::GetAttributesRequest>(request.payload);
  return dispatcher_->getattr(requireInode(message.inode()), request.context)
      .thenValue([](struct stat&& attributes) {
        fskit::rpc::v1::GetAttributesResponse response;
        *response.mutable_attributes() = makeAttributes(attributes);
        return Reply{.payload = response.SerializeAsString()};
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleSetAttributes(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::SetAttributesRequest>(request.payload);
  if (!message.has_attributes()) {
    throw std::system_error(
        EINVAL, std::generic_category(), "missing FSKit RPC attributes");
  }

  const auto& source = message.attributes();
  DesiredMetadata desired;
  if (source.has_size()) {
    desired.size = source.size();
  }
  if (source.has_mode()) {
    desired.mode = source.mode();
  }
  if (source.has_access_time()) {
    desired.atime = makeTimespec(source.access_time());
  }
  if (source.has_modification_time()) {
    desired.mtime = makeTimespec(source.modification_time());
  }
  return dispatcher_
      ->setattr(requireInode(message.inode()), desired, request.context)
      .thenValue([](struct stat&& attributes) {
        fskit::rpc::v1::SetAttributesResponse response;
        *response.mutable_attributes() = makeAttributes(attributes);
        return Reply{.payload = response.SerializeAsString()};
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleLookup(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::LookupRequest>(request.payload);
  return dispatcher_
      ->lookupIfExists(
          requireInode(message.parent_inode()),
          PathComponent{message.name()},
          request.context)
      .thenValue(
          [this, requested = message.name()](
              std::optional<FSKitDispatcher::LookupRes>&& child) -> Reply {
            if (!child) {
              return Reply{.error = ENOENT};
            }
            const auto& [inode, attributes, storedName] = *child;
            try {
              fskit::rpc::v1::LookupResponse response;
              *response.mutable_attributes() = makeAttributes(attributes);
              response.mutable_attributes()->set_inode(inode.get());
              response.set_reference_count(1);
              if (storedName.view() != requested) {
                response.set_name(storedName.asString());
              }
              return Reply{
                  .payload = response.SerializeAsString(), .reference = inode};
            } catch (...) {
              dispatcher_->reclaim(inode, 1);
              throw;
            }
          });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleVerifyRoot(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::VerifyRootRequest>(request.payload);
  return dispatcher_
      ->getattr(requireInode(message.root_inode()), request.context)
      .thenValue([](struct stat&& attributes) {
        fskit::rpc::v1::VerifyRootResponse response;
        *response.mutable_attributes() = makeAttributes(attributes);
        return Reply{.payload = response.SerializeAsString()};
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleReadDirectory(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::ReadDirectoryRequest>(request.payload);
  if (message.cookie() >
          static_cast<uint64_t>(std::numeric_limits<FileOffset>::max()) ||
      message.verifier() > 1 || message.maximum_bytes() == 0) {
    throw std::system_error(
        EINVAL, std::generic_category(), "invalid FSKit RPC readdir request");
  }
  const auto maximumPayload = std::min<uint32_t>(
      message.maximum_bytes(),
      fskit::rpc::kMaximumFrameBytes - fskit::rpc::kFrameHeaderSize);
  const auto budget =
      readdirBudget(maximumPayload, message.requested_attributes() != 0);
  return dispatcher_
      ->readdir(
          requireInode(message.directory_inode()),
          static_cast<FileOffset>(message.cookie()),
          256,
          budget,
          message.requested_attributes(),
          request.context)
      .thenValue([maximumPayload](FSKitDispatcher::ReaddirRes&& page) {
        auto [payload, length] = encodeReaddirPage(page, maximumPayload);
        return Reply{.encoded = std::move(payload), .encodedLength = length};
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleReadLink(
    Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::ReadLinkRequest>(request.payload);
  const auto inode = requireInode(message.inode());
  auto linkTarget = dispatcher_->readlink(inode, request.context);
  return std::move(linkTarget)
      .thenValue([this, inode, context = std::move(request.context)](
                     std::string&& target) {
        return dispatcher_->getattr(inode, context)
            .thenValue([target = std::move(target)](struct stat&& attributes) {
              fskit::rpc::v1::ReadLinkResponse response;
              response.set_target(target);
              *response.mutable_attributes() = makeAttributes(attributes);
              return Reply{.payload = response.SerializeAsString()};
            });
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleRead(
    Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::ReadRequest>(request.payload);
  if (message.size() > negotiatedReadBytes_.load(std::memory_order_acquire) ||
      message.offset() >
          static_cast<uint64_t>(std::numeric_limits<FileOffset>::max())) {
    throw std::system_error(
        EINVAL, std::generic_category(), "invalid FSKit RPC read request");
  }
  const auto inode = requireInode(message.inode());
  auto contents = dispatcher_->read(
      inode,
      message.size(),
      static_cast<FileOffset>(message.offset()),
      request.context);
  // The file data rides as raw frame bytes straight from the dispatcher's
  // IOBuf chain; it never passes through Protobuf.
  if (message.requested_attributes() == 0) {
    return std::move(contents).thenValue(
        [](FSKitDispatcher::ReadRes&& readResult) {
          return Reply{
              .payload = fskit::rpc::v1::ReadResponse{}.SerializeAsString(),
              .raw = std::move(readResult.data)};
        });
  }
  return std::move(contents).thenValue(
      [this, inode, context = std::move(request.context)](
          FSKitDispatcher::ReadRes&& readResult) {
        return dispatcher_->getattr(inode, context)
            .thenValue([data = std::move(readResult.data)](
                           struct stat&& attributes) mutable {
              fskit::rpc::v1::ReadResponse response;
              *response.mutable_attributes() = makeAttributes(attributes);
              return Reply{
                  .payload = response.SerializeAsString(),
                  .raw = std::move(data)};
            });
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleWrite(
    Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::WriteRequest>(request.payload);
  if (request.raw.size() >
          negotiatedWriteBytes_.load(std::memory_order_acquire) ||
      request.raw.empty() ||
      message.offset() >
          static_cast<uint64_t>(std::numeric_limits<FileOffset>::max())) {
    throw std::system_error(
        EINVAL, std::generic_category(), "invalid FSKit RPC write request");
  }
  const auto inode = requireInode(message.inode());
  // Hand the socket buffer itself to the inode layer instead of copying it.
  auto raw = std::make_unique<std::vector<uint8_t>>(std::move(request.raw));
  auto* bytes = raw->data();
  const auto length = raw->size();
  auto data = folly::IOBuf::takeOwnership(
      bytes,
      length,
      [](void* /*buf*/, void* userData) {
        delete static_cast<std::vector<uint8_t>*>(userData);
      },
      raw.release());
  auto applied = dispatcher_->write(
      inode,
      std::move(data),
      static_cast<FileOffset>(message.offset()),
      request.context);
  if (message.requested_attributes() == 0) {
    return std::move(applied).thenValue([](size_t written) {
      fskit::rpc::v1::WriteResponse response;
      response.set_written(static_cast<uint32_t>(written));
      return Reply{.payload = response.SerializeAsString()};
    });
  }
  return std::move(applied).thenValue(
      [this, inode, context = std::move(request.context)](size_t written) {
        return dispatcher_->getattr(inode, context)
            .thenValue([written](struct stat&& attributes) {
              fskit::rpc::v1::WriteResponse response;
              response.set_written(static_cast<uint32_t>(written));
              *response.mutable_attributes() = makeAttributes(attributes);
              return Reply{.payload = response.SerializeAsString()};
            });
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleFsync(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::FsyncRequest>(request.payload);
  const auto inode = requireInode(message.inode());
  return dispatcher_->fsync(inode, message.data_only(), request.context)
      .thenValue([](folly::Unit) {
        // The extension discards post-fsync attributes, so none are fetched.
        return Reply{
            .payload = fskit::rpc::v1::FsyncResponse{}.SerializeAsString()};
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleCreate(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::CreateRequest>(request.payload);
  const auto parent = requireInode(message.parent_inode());
  return dispatcher_
      ->create(
          parent,
          PathComponent{message.name()},
          message.mode(),
          request.context)
      .thenValue([this](FSKitDispatcher::CreateRes&& created) {
        return createReply(created.ino, created.attr, created.parent);
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleMkdir(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::CreateRequest>(request.payload);
  const auto parent = requireInode(message.parent_inode());
  return dispatcher_
      ->mkdir(
          parent,
          PathComponent{message.name()},
          message.mode(),
          request.context)
      .thenValue([this](FSKitDispatcher::CreateRes&& created) {
        return createReply(created.ino, created.attr, created.parent);
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleSymlink(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::SymlinkRequest>(request.payload);
  const auto parent = requireInode(message.parent_inode());
  return dispatcher_
      ->symlink(
          parent,
          PathComponent{message.name()},
          message.target(),
          request.context)
      .thenValue([this](FSKitDispatcher::CreateRes&& created) {
        return createReply(created.ino, created.attr, created.parent);
      });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleMakeSocket(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::CreateRequest>(request.payload);
  const auto parent = requireInode(message.parent_inode());
  return dispatcher_
      ->mknod(
          parent,
          PathComponent{message.name()},
          S_IFSOCK | (message.mode() & 07777),
          0,
          request.context)
      .thenValue([this](FSKitDispatcher::CreateRes&& created) {
        return createReply(created.ino, created.attr, created.parent);
      });
}

FSKitRpcChannel::Reply FSKitRpcChannel::createReply(
    InodeNumber child,
    const struct stat& childAttributes,
    const struct stat& parentAttributes) {
  try {
    fskit::rpc::v1::CreateResponse response;
    *response.mutable_child_attributes() = makeAttributes(childAttributes);
    response.mutable_child_attributes()->set_inode(child.get());
    *response.mutable_parent_attributes() = makeAttributes(parentAttributes);
    response.set_child_reference_count(1);
    return Reply{.payload = response.SerializeAsString(), .reference = child};
  } catch (...) {
    dispatcher_->reclaim(child, 1);
    throw;
  }
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleRemove(
    const Request& request,
    bool directory) {
  const auto message =
      parseMessage<fskit::rpc::v1::RemoveRequest>(request.payload);
  const auto parent = requireInode(message.parent_inode());
  auto removal = directory
      ? dispatcher_->rmdir(
            parent, PathComponent{message.name()}, request.context)
      : dispatcher_->unlink(
            parent, PathComponent{message.name()}, request.context);
  return std::move(removal).thenValue([](FSKitDispatcher::RemoveRes&& removed) {
    fskit::rpc::v1::RemoveResponse response;
    *response.mutable_removed_attributes() = makeAttributes(removed.removed);
    *response.mutable_parent_attributes() = makeAttributes(removed.dir);
    return Reply{.payload = response.SerializeAsString()};
  });
}

ImmediateFuture<FSKitRpcChannel::Reply> FSKitRpcChannel::handleRename(
    const Request& request) {
  const auto message =
      parseMessage<fskit::rpc::v1::RenameRequest>(request.payload);
  const auto sourceParent = requireInode(message.source_parent_inode());
  const auto destinationParent =
      requireInode(message.destination_parent_inode());
  return dispatcher_
      ->rename(
          sourceParent,
          PathComponent{message.source_name()},
          destinationParent,
          PathComponent{message.destination_name()},
          request.context)
      .thenValue([](FSKitDispatcher::RenameRes&& renamed) {
        fskit::rpc::v1::RenameResponse response;
        *response.mutable_moved_attributes() = makeAttributes(renamed.moved);
        *response.mutable_source_parent_attributes() =
            makeAttributes(renamed.fromDir);
        *response.mutable_destination_parent_attributes() =
            makeAttributes(renamed.toDir);
        if (renamed.replaced) {
          *response.mutable_overwritten_attributes() =
              makeAttributes(*renamed.replaced);
        }
        return Reply{.payload = response.SerializeAsString()};
      });
}

void FSKitRpcChannel::handleReclaim(const Request& request) {
  if (!helloComplete_.load(std::memory_order_acquire) || !dispatcher_) {
    throw std::system_error(
        EOPNOTSUPP, std::generic_category(), "FSKit RPC is not ready");
  }
  const auto message =
      parseMessage<fskit::rpc::v1::ReclaimRequest>(request.payload);
  for (const auto& reference : message.references()) {
    dispatcher_->reclaim(requireInode(reference.inode()), reference.count());
  }
  if (request.header.requestId != 0) {
    sendResponse(request.header, {});
  }
}

void FSKitRpcChannel::handleInvalidationAck(const Request& request) {
  if (!helloComplete_.load(std::memory_order_acquire)) {
    throw std::system_error(
        EPROTO,
        std::generic_category(),
        "FSKit RPC invalidation acknowledgement before Hello");
  }
  const auto message =
      parseMessage<fskit::rpc::v1::InvalidationAck>(request.payload);
  std::vector<folly::Promise<folly::Unit>> completed;
  {
    auto state = invalidations_.wlock();
    const auto sequence = message.highest_contiguous_sequence();
    if (sequence < state->highestAcknowledgedSequence ||
        sequence > state->lastSentSequence) {
      throw std::system_error(
          EPROTO,
          std::generic_category(),
          "invalid FSKit RPC invalidation acknowledgement");
    }
    state->highestAcknowledgedSequence = sequence;
    auto waiter = state->waiters.begin();
    while (waiter != state->waiters.end()) {
      if (waiter->sequence <= sequence) {
        completed.push_back(std::move(waiter->promise));
        waiter = state->waiters.erase(waiter);
      } else {
        ++waiter;
      }
    }
  }
  for (auto& promise : completed) {
    promise.setValue(folly::unit);
  }
}

/**
 * Runs on the session thread once the reader has stopped for takeoverStop(),
 * before it waits for the requests it read. Fails the fences that wait, and
 * every later one at once, because their acknowledgements go to the channel
 * that gets the socket. So no fence deadline can end a session that is being
 * handed over. Invalidations are still queued and sent.
 */
void FSKitRpcChannel::closeFences() {
  std::vector<folly::Promise<folly::Unit>> waiters;
  {
    auto state = invalidations_.wlock();
    state->fencesClosed = true;
    for (auto& waiter : state->waiters) {
      waiters.push_back(std::move(waiter.promise));
    }
    state->waiters.clear();
  }
  for (auto& promise : waiters) {
    promise.setException(
        std::system_error(EIO, std::generic_category(), kHandedOver));
  }
}

/**
 * Runs on the session thread after closeFences(), once every request has
 * finished and the dispatch pool is joined, so no request can queue another
 * invalidation. Sends what is queued and stops the queue under
 * invalidationSendMutex_, after which this channel writes nothing on a socket
 * that belongs to the channel that gets it. That channel numbers on from the
 * sequences returned here, so it accepts the acknowledgements of the batches
 * sent here. Returns nothing when the session can't be handed over.
 */
std::optional<FSKitInvalidationSequences>
FSKitRpcChannel::stopInvalidationsForHandOver() {
  std::lock_guard sendGuard{invalidationSendMutex_};
  // Thrift work can still queue while a batch is sent.
  for (;;) {
    std::vector<Invalidation> pending;
    {
      auto state = invalidations_.wlock();
      if (state->stopped || stopRequested_.load(std::memory_order_acquire)) {
        return std::nullopt;
      }
      if (state->pending.empty()) {
        state->stopped = true;
        return FSKitInvalidationSequences{
            .next = state->nextSequence,
            .lastSent = state->lastSentSequence,
            .acknowledged = state->highestAcknowledgedSequence,
        };
      }
      pending.swap(state->pending);
      state->lastSentSequence = pending.back().sequence;
    }
    try {
      sendInvalidationBatch(std::move(pending));
    } catch (const std::exception& error) {
      XLOGF(
          WARN,
          "FSKit RPC takeover could not send its invalidations: {}",
          error.what());
      return std::nullopt;
    }
  }
}

void FSKitRpcChannel::sendResponse(
    const fskit::rpc::FrameHeader& request,
    std::string_view payload,
    uint32_t error,
    const folly::IOBuf* raw) {
  size_t rawLength = 0;
  folly::small_vector<iovec, 4> buffers;
  buffers.push_back(iovec{nullptr, 0});
  buffers.push_back(
      iovec{
          .iov_base = const_cast<char*>(payload.data()),
          .iov_len = payload.size(),
      });
  if (raw != nullptr) {
    const folly::IOBuf* buffer = raw;
    do {
      if (buffer->length() > 0) {
        buffers.push_back(
            iovec{
                .iov_base = const_cast<uint8_t*>(buffer->data()),
                .iov_len = buffer->length(),
            });
        rawLength += buffer->length();
      }
      buffer = buffer->next();
    } while (buffer != raw);
  }
  const auto header = fskit::rpc::encodeFrameHeader(
      fskit::rpc::FrameHeader{
          .kind = fskit::rpc::FrameKind::Response,
          .opcode = request.opcode,
          .requestId = request.requestId,
          .payloadLength = static_cast<uint32_t>(payload.size()),
          .rawLength = static_cast<uint32_t>(rawLength),
          .error = error,
      });
  buffers[0] = iovec{
      .iov_base = const_cast<uint8_t*>(header.data()),
      .iov_len = header.size(),
  };
  writeFrame(buffers.data(), buffers.size());
}

void FSKitRpcChannel::writeFrame(const iovec* buffers, size_t count) {
  std::lock_guard<std::mutex> guard{writeMutex_};
  // requestStop() sets the flag before it shuts the socket down, so the socket
  // may still take bytes here, behind another writer's partial frame.
  if (stopRequested_.load(std::memory_order_acquire)) {
    throw std::system_error(
        EPIPE, std::generic_category(), "FSKit RPC session stopped");
  }
  try {
    writeFully(socket_.fd(), buffers, count);
  } catch (const std::exception& error) {
    if (!stopRequested_.load(std::memory_order_acquire)) {
      XLOGF(WARN, "FSKit RPC write failed; disconnecting: {}", error.what());
    }
    // The failed write may have left a partial frame on the stream. Stop
    // before releasing the lock so no other frame can follow it, and so
    // waiting writers fail at once rather than each timing out.
    requestStop();
    throw;
  }
}

void FSKitRpcChannel::requestStop() {
  if (!stopRequested_.exchange(true, std::memory_order_acq_rel)) {
    shutdown(socket_.fd(), SHUT_RDWR);
    // After the peer's shutdown() the call above fails and wakes no sender.
    shutdown(socket_.fd(), SHUT_WR);
  }
}

void FSKitRpcChannel::sendInvalidationBatch(
    std::vector<Invalidation> invalidations) {
  if (!helloComplete_.load(std::memory_order_acquire)) {
    throw std::system_error(
        EPROTO, std::generic_category(), "FSKit RPC invalidation before Hello");
  }
  if ((negotiatedFeatures_.load(std::memory_order_acquire) &
       fskit::rpc::kFeatureInvalidationAcks) == 0) {
    throw std::system_error(
        EOPNOTSUPP,
        std::generic_category(),
        "FSKit RPC peer does not support invalidation acknowledgements");
  }
  fskit::rpc::v1::InvalidationBatch batch;
  // Accounted incrementally: whole-message ByteSizeLong() per appended
  // invalidation re-walks every prior one and turns batching quadratic.
  size_t serializedSize = 0;
  const auto encodeInvalidation = [](const Invalidation& invalidation) {
    fskit::rpc::v1::Invalidation encoded;
    encoded.set_sequence(invalidation.sequence);
    if (invalidation.name) {
      auto* entry = encoded.mutable_entry();
      entry->set_parent_inode(invalidation.inode.get());
      const auto name = invalidation.name->view();
      entry->set_name(name.data(), name.size());
    } else {
      auto* inode = encoded.mutable_inode();
      inode->set_inode(invalidation.inode.get());
      inode->set_offset(invalidation.offset);
      inode->set_length(invalidation.length);
    }
    return encoded;
  };
  const auto sendBatch = [this, &batch] {
    const auto payload = batch.SerializeAsString();
    const auto header = fskit::rpc::encodeFrameHeader(
        fskit::rpc::FrameHeader{
            .kind = fskit::rpc::FrameKind::Notification,
            .opcode = fskit::rpc::Opcode::InvalidationBatch,
            .requestId = 0,
            .payloadLength = static_cast<uint32_t>(payload.size()),
        });
    std::array<iovec, 2> buffers{
        iovec{
            .iov_base = const_cast<uint8_t*>(header.data()),
            .iov_len = header.size(),
        },
        iovec{
            .iov_base = const_cast<char*>(payload.data()),
            .iov_len = payload.size(),
        },
    };
    writeFrame(buffers.data(), buffers.size());
  };
  const size_t maximumPayload =
      negotiatedFrameBytes_.load(std::memory_order_acquire) -
      fskit::rpc::kFrameHeaderSize;
  for (auto& invalidation : invalidations) {
    auto encoded = encodeInvalidation(invalidation);
    const auto entrySize = encoded.ByteSizeLong();
    const auto wireSize = 1 + varintLength(entrySize) + entrySize;
    if (wireSize > maximumPayload) {
      throw std::system_error(
          EOVERFLOW,
          std::generic_category(),
          "FSKit RPC invalidation exceeds frame limit");
    }
    if (serializedSize + wireSize > maximumPayload) {
      sendBatch();
      batch.Clear();
      serializedSize = 0;
    }
    serializedSize += wireSize;
    *batch.add_invalidations() = std::move(encoded);
  }
  if (!batch.invalidations().empty()) {
    sendBatch();
  }
}

bool FSKitRpcChannel::failInvalidations(int error, bool onlyExpired) {
  std::vector<folly::Promise<folly::Unit>> waiters;
  {
    auto state = invalidations_.wlock();
    if (state->stopped) {
      return false;
    }
    // The oldest fence is checked under the lock that stops the queue,
    // because the session thread can acknowledge it at any time.
    if (onlyExpired &&
        (state->waiters.empty() ||
         state->waiters.front().deadline > std::chrono::steady_clock::now())) {
      return false;
    }
    state->stopped = true;
    state->pending.clear();
    waiters.reserve(state->waiters.size());
    for (auto& waiter : state->waiters) {
      waiters.push_back(std::move(waiter.promise));
    }
    state->waiters.clear();
  }
  for (auto& promise : waiters) {
    promise.setException(
        std::system_error(error, std::generic_category(), "FSKit RPC stopped"));
  }
  return true;
}

void FSKitRpcChannel::finishSession(
    std::optional<FSKitInvalidationSequences> handOver) {
  failInvalidations();
  if (!sessionFinished_.exchange(true, std::memory_order_acq_rel)) {
    std::optional<FSKitChannelData> takeoverData;
    // Only the thread that first sets stopRequested_ may shut down or move
    // the socket.
    if (handOver && !stopRequested_.exchange(true, std::memory_order_acq_rel)) {
      takeoverData = FSKitChannelData{
          .fd = std::move(socket_),
          .protocolVersion = fskit::rpc::kProtocolVersion,
          .features = negotiatedFeatures_.load(std::memory_order_acquire),
          .unreadBytes = reader_->takeBufferedBytes(),
          .invalidationSequences = *handOver,
          .limits =
              FSKitRpcLimits{
                  .frameBytes =
                      negotiatedFrameBytes_.load(std::memory_order_acquire),
                  .readBytes =
                      negotiatedReadBytes_.load(std::memory_order_acquire),
                  .writeBytes =
                      negotiatedWriteBytes_.load(std::memory_order_acquire),
              },
      };
      const auto& limits = takeoverData->limits;
      XLOGF(
          INFO,
          "FSKit RPC session handed over with {} unread bytes; invalidations: "
          "next {}, last sent {}, acknowledged {}; limits: frame {}, read {}, "
          "write {}",
          takeoverData->unreadBytes.size(),
          handOver->next,
          handOver->lastSent,
          handOver->acknowledged,
          limits.frameBytes,
          limits.readBytes,
          limits.writeBytes);
    }
    stopPromise_.setValue(
        std::make_unique<FSKitRpcStopData>(std::move(takeoverData)));
  }
}

} // namespace facebook::eden
