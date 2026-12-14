/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <fb303/ServiceData.h>
#include <folly/ExceptionWrapper.h>
#include <folly/File.h>
#include <folly/Portability.h>
#include <folly/futures/Future.h>
#include <folly/io/IOBuf.h>
#include <folly/system/ThreadName.h>
#include <gtest/gtest.h>

#include <dirent.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <time.h>
#include <unistd.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <future>
#include <limits>
#include <map>
#include <mutex>
#include <optional>
#include <set>
#include <span>
#include <system_error>
#include <vector>

#include "eden/common/utils/ProcessInfoCache.h"
#include "eden/fs/fskit/FSKitDispatcher.h"
#include "eden/fs/fskit/rpc/FSKitRpc.pb.h"
#include "eden/fs/fskit/rpc/FSKitRpcChannel.h"
#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"
#include "eden/fs/inodes/InodeMetadata.h"
#include "eden/fs/store/ImportPriority.h"
#include "eden/fs/store/ObjectFetchContext.h"
#include "eden/fs/takeover/TakeoverData.h"
#include "eden/fs/telemetry/EdenStats.h"

namespace facebook::eden {
namespace {

using namespace std::chrono_literals;

// getattr of this inode holds its dispatch thread until
// releaseBlockedGetattrs().
constexpr uint64_t kBlockedInode = 7;
// Calls of this inode answer as the child does, once the test completes them.
// They hold no thread meanwhile.
constexpr uint64_t kPendingInode = 8;
// A reclaim of this inode holds the thread that runs it, which for a one-way
// Reclaim is the channel's reader, until releaseBlockedReclaims().
constexpr uint64_t kBlockedReclaimInode = 9;
// Reclaims of this inode mark how far the reader has read, for
// waitForFramesRead().
constexpr uint64_t kReadMarkInode = 10;

class MetadataDispatcher final : public FSKitDispatcher {
 public:
  MetadataDispatcher() : FSKitDispatcher{makeRefPtr<EdenStats>()} {
    root_.st_ino = 1;
    root_.st_mode = S_IFDIR | 0755;
    root_.st_nlink = 2;
    child_.st_ino = 42;
    child_.st_mode = S_IFREG | 0644;
    child_.st_nlink = 1;
    child_.st_size = contents_.size();
    overwritten_.st_ino = 84;
    overwritten_.st_mode = S_IFREG | 0600;
    overwritten_.st_nlink = 1;
    overwritten_.st_size = 4;
  }

  ImmediateFuture<struct stat> getattr(
      InodeNumber ino,
      const ObjectFetchContextPtr& context) override {
    std::unique_lock lock{mutex_};
    getattrFetch_ = FetchInfo{
        context->getCause(),
        context->getPriority(),
        std::string{context->getCauseDetail().value_or("")}};
    getattrThreads_.push_back(folly::getCurrentThreadName().value_or(""));
    if (ino == InodeNumber{kBlockedInode}) {
      blockedGetattrsCondition_.wait(
          lock, [this] { return blockedGetattrsReleased_; });
      return child_;
    }
    struct stat attributes{};
    if (ino == InodeNumber{1}) {
      attributes = root_;
    } else if (ino == InodeNumber{42} || ino == InodeNumber{kPendingInode}) {
      attributes = child_;
    } else {
      throw std::system_error(ENOENT, std::generic_category());
    }
    lock.unlock();
    if (!pends(ino)) {
      return attributes;
    }
    return pending(attributes);
  }

  ImmediateFuture<struct stat> setattr(
      InodeNumber ino,
      const DesiredMetadata& metadata,
      const ObjectFetchContextPtr& /*context*/) override {
    std::lock_guard guard{mutex_};
    if (ino != InodeNumber{42}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    if (metadata.mode) {
      child_.st_mode = (child_.st_mode & S_IFMT) | *metadata.mode;
    }
    if (metadata.size) {
      child_.st_size = static_cast<off_t>(*metadata.size);
    }
    if (metadata.atime) {
      child_.st_atimespec = *metadata.atime;
    }
    if (metadata.mtime) {
      child_.st_mtimespec = *metadata.mtime;
    }
    return child_;
  }

  // "child" is stored under that spelling and also answers to "CHILD", as an
  // entry of a case-insensitive directory would.
  ImmediateFuture<LookupRes> lookup(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& /*context*/) override {
    if (dir != InodeNumber{1} ||
        (name != PathComponent{"child"} && name != PathComponent{"CHILD"})) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    std::lock_guard guard{mutex_};
    return LookupRes{InodeNumber{42}, child_, PathComponent{"child"}};
  }

  ImmediateFuture<std::optional<LookupRes>> lookupIfExists(
      InodeNumber dir,
      PathComponent name,
      const ObjectFetchContextPtr& context) override {
    if (dir == InodeNumber{1} && name == PathComponent{"absent"}) {
      return std::optional<LookupRes>{};
    }
    if (dir == InodeNumber{1} && name == PathComponent{"pending"}) {
      std::unique_lock lock{mutex_};
      std::optional found{
          LookupRes{InodeNumber{42}, child_, PathComponent{"pending"}}};
      lock.unlock();
      return pending(std::move(found));
    }
    return FSKitDispatcher::lookupIfExists(dir, std::move(name), context);
  }

  ImmediateFuture<std::string> readlink(
      InodeNumber ino,
      const ObjectFetchContextPtr&) override {
    if (ino == InodeNumber{kPendingInode}) {
      return pending(std::string{"target"});
    }
    if (ino != InodeNumber{42}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    return std::string{"target"};
  }

  ImmediateFuture<ReadRes> read(
      InodeNumber ino,
      size_t size,
      FileOffset offset,
      const ObjectFetchContextPtr&) override {
    if ((ino != InodeNumber{42} && ino != InodeNumber{kPendingInode}) ||
        offset < 0) {
      throw std::system_error(EINVAL, std::generic_category());
    }
    std::unique_lock lock{mutex_};
    const auto start = std::min(static_cast<size_t>(offset), contents_.size());
    const auto length = std::min(size, contents_.size() - start);
    // Two segments, so that a read reply carries an IOBuf chain.
    const auto first = length / 2;
    auto data = folly::IOBuf::copyBuffer(contents_.data() + start, first);
    data->appendToChain(
        folly::IOBuf::copyBuffer(
            contents_.data() + start + first, length - first));
    ReadRes result{std::move(data), start + length == contents_.size()};
    lock.unlock();
    if (ino == InodeNumber{kPendingInode}) {
      return pending(std::move(result));
    }
    return result;
  }

  ImmediateFuture<size_t> write(
      InodeNumber ino,
      std::unique_ptr<folly::IOBuf> data,
      FileOffset offset,
      const ObjectFetchContextPtr&) override {
    if ((ino != InodeNumber{42} && ino != InodeNumber{kPendingInode}) ||
        offset < 0) {
      throw std::system_error(EINVAL, std::generic_category());
    }
    std::unique_lock lock{mutex_};
    const auto range = data->coalesce();
    const auto start = static_cast<size_t>(offset);
    if (contents_.size() < start) {
      contents_.resize(start, '\0');
    }
    contents_.replace(
        start,
        range.size(),
        reinterpret_cast<const char*>(range.data()),
        range.size());
    child_.st_size = contents_.size();
    lock.unlock();
    if (ino == InodeNumber{kPendingInode}) {
      return pending(range.size());
    }
    return range.size();
  }

  std::string contents() {
    std::lock_guard guard{mutex_};
    return contents_;
  }

  ImmediateFuture<folly::Unit>
  fsync(InodeNumber ino, bool, const ObjectFetchContextPtr&) override {
    if (ino != InodeNumber{42}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    return folly::unit;
  }

  ImmediateFuture<CreateRes> create(
      InodeNumber parent,
      PathComponent,
      mode_t mode,
      const ObjectFetchContextPtr&) override {
    ++creates_;
    auto created = createChild(parent, S_IFREG | (mode & 07777));
    if (pends(parent)) {
      return pending(std::move(created));
    }
    return created;
  }

  ImmediateFuture<CreateRes> mkdir(
      InodeNumber parent,
      PathComponent,
      mode_t mode,
      const ObjectFetchContextPtr&) override {
    return createChild(parent, S_IFDIR | (mode & 07777));
  }

  ImmediateFuture<CreateRes> symlink(
      InodeNumber parent,
      PathComponent,
      folly::StringPiece,
      const ObjectFetchContextPtr&) override {
    return createChild(parent, S_IFLNK | 0777);
  }

  ImmediateFuture<CreateRes> mknod(
      InodeNumber parent,
      PathComponent,
      mode_t mode,
      dev_t,
      const ObjectFetchContextPtr&) override {
    return createChild(parent, mode);
  }

  ImmediateFuture<RemoveRes> unlink(
      InodeNumber parent,
      PathComponent name,
      const ObjectFetchContextPtr&) override {
    ++unlinks_;
    auto removed = removeChild(parent, name);
    if (pends(InodeNumber{42})) {
      return pending(removed);
    }
    return removed;
  }

  ImmediateFuture<RemoveRes> rmdir(
      InodeNumber parent,
      PathComponent name,
      const ObjectFetchContextPtr&) override {
    {
      std::lock_guard guard{mutex_};
      ++rmdirs_;
    }
    return removeChild(parent, name);
  }

  ImmediateFuture<RenameRes> rename(
      InodeNumber sourceParent,
      PathComponent sourceName,
      InodeNumber destinationParent,
      PathComponent destinationName,
      const ObjectFetchContextPtr&) override {
    if (sourceParent != InodeNumber{1} || destinationParent != InodeNumber{1} ||
        sourceName == PathComponent{"missing"}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    std::unique_lock lock{mutex_};
    ++renames_;
    RenameRes result{
        child_,
        root_,
        root_,
        destinationName == PathComponent{"overwritten"}
            ? std::optional<struct stat>{overwritten_}
            : std::nullopt};
    // Lets a test tell the destination directory's attributes from the
    // source directory's, which is the same directory here.
    ++result.toDir.st_nlink;
    lock.unlock();
    if (pends(InodeNumber{42})) {
      return pending(std::move(result));
    }
    return result;
  }

  ImmediateFuture<ReaddirRes> readdir(
      InodeNumber dir,
      FileOffset offset,
      uint32_t count,
      ReaddirBudget budget,
      uint64_t requestedAttributes,
      const ObjectFetchContextPtr&) override {
    std::lock_guard guard{mutex_};
    if (dir == InodeNumber{kScriptedDirectory}) {
      lastReaddirPage_ = scriptedPage_;
      return scriptedPage_;
    }
    std::vector<ReaddirEntry> listing;
    if (dir == InodeNumber{1}) {
      const auto attributes = requestedAttributes == 0
          ? std::nullopt
          : std::optional<struct stat>{child_};
      listing = {
          ReaddirEntry{InodeNumber{42}, "child", DT_REG, 44, attributes},
          ReaddirEntry{InodeNumber{43}, "sibling", DT_REG, 45, attributes},
      };
    } else if (dir == InodeNumber{kLongDirectory}) {
      const auto attributes = requestedAttributes == 0
          ? std::nullopt
          : std::optional<struct stat>{largeAttributes()};
      for (uint64_t i = 0; i < kLongNameCount; ++i) {
        const auto ino = (uint64_t{1} << 62) + i;
        listing.push_back(
            ReaddirEntry{
                InodeNumber{ino},
                longName(i),
                DT_REG,
                static_cast<FileOffset>(ino + 2),
                attributes});
      }
    }
    auto next = listing.begin();
    if (offset != 0) {
      next = std::find_if(next, listing.end(), [&](const ReaddirEntry& entry) {
        return entry.cookie == offset;
      });
    }
    if (next == listing.end() || count == 0) {
      throw std::system_error(EINVAL, std::generic_category());
    }
    if (offset != 0) {
      ++next;
    }

    ReaddirRes page{{}, 1, false};
    size_t usedBytes = 0;
    for (; next != listing.end() && page.entries.size() < count; ++next) {
      const auto entryBytes = budget.entryBytes + next->name.size();
      if (!page.entries.empty() && usedBytes + entryBytes > budget.bytes) {
        break;
      }
      usedBytes += entryBytes;
      page.entries.push_back(*next);
    }
    page.isEof = next == listing.end();
    lastReaddirPageSize_ = page.entries.size();
    lastReaddirPage_ = page;
    return page;
  }

  // With attributes, 256 of this directory's entries take more than 64 KiB on
  // the wire.
  static constexpr uint64_t kLongDirectory = 2;
  static constexpr uint64_t kLongNameCount = 300;

  // readdir of this directory returns the page of setScriptedPage() as it is,
  // whatever the cookie, the count and the budget of the request are.
  static constexpr uint64_t kScriptedDirectory = 3;

  void setScriptedPage(ReaddirRes page) {
    std::lock_guard guard{mutex_};
    scriptedPage_ = std::move(page);
  }

  ReaddirRes lastReaddirPage() {
    std::lock_guard guard{mutex_};
    return lastReaddirPage_;
  }

  static std::string longName(uint64_t index) {
    auto name = std::to_string(index);
    name.insert(0, 250 - name.size(), '0');
    return name;
  }

  size_t lastReaddirPageSize() {
    std::lock_guard guard{mutex_};
    return lastReaddirPageSize_;
  }

  int renames() {
    std::lock_guard guard{mutex_};
    return renames_;
  }

  int rmdirs() {
    std::lock_guard guard{mutex_};
    return rmdirs_;
  }

  void reclaim(InodeNumber ino, uint64_t count) override {
    {
      std::unique_lock lock{mutex_};
      if (ino == InodeNumber{kBlockedReclaimInode}) {
        ++blockedReclaimsStarted_;
        blockedReclaimsCondition_.notify_all();
        blockedReclaimsCondition_.wait(
            lock, [this] { return blockedReclaimsReleased_; });
      }
      reclaimed_.emplace_back(ino.get(), count);
    }
    reclaimedCondition_.notify_all();
  }

  bool waitForBlockedReclaim(size_t count = 1) {
    std::unique_lock lock{mutex_};
    return blockedReclaimsCondition_.wait_for(
        lock, 10s, [&] { return blockedReclaimsStarted_ >= count; });
  }

  void releaseBlockedReclaims() {
    {
      std::lock_guard guard{mutex_};
      blockedReclaimsReleased_ = true;
    }
    blockedReclaimsCondition_.notify_all();
  }

  bool waitForReclaim(
      uint64_t ino,
      uint64_t count,
      std::chrono::milliseconds timeout = 10s) {
    std::unique_lock lock{mutex_};
    return reclaimedCondition_.wait_for(lock, timeout, [&] {
      return std::find(
                 reclaimed_.begin(), reclaimed_.end(), std::pair{ino, count}) !=
          reclaimed_.end();
    });
  }

  std::vector<std::pair<uint64_t, uint64_t>> reclaims() {
    std::lock_guard guard{mutex_};
    return reclaimed_;
  }

  // The number of reclaim() calls for `ino`.
  int reclaims(uint64_t ino) {
    std::lock_guard guard{mutex_};
    return static_cast<int>(std::count_if(
        reclaimed_.begin(), reclaimed_.end(), [&](const auto& reclaimed) {
          return reclaimed.first == ino;
        }));
  }

  int creates() const {
    return creates_;
  }

  int unlinks() const {
    return unlinks_;
  }

  struct FetchInfo {
    ObjectFetchContext::Cause cause;
    ImportPriority priority;
    std::string detail;
  };

  // What the last getattr() was asked to fetch with.
  std::optional<FetchInfo> getattrFetch() {
    std::lock_guard guard{mutex_};
    return getattrFetch_;
  }

  // The name of the thread that made each getattr() call, in order.
  std::vector<std::string> getattrThreads() {
    std::lock_guard guard{mutex_};
    return getattrThreads_;
  }

  void releaseBlockedGetattrs() {
    {
      std::lock_guard guard{mutex_};
      blockedGetattrsReleased_ = true;
    }
    blockedGetattrsCondition_.notify_all();
  }

  // getattr(), readlink(), read() and write() of kPendingInode, and a
  // lookupIfExists() of "pending" in the root, are pending calls. A call's
  // index is its position in the order the calls were made, from 0. It keeps
  // that index after it is completed.
  //
  // After pendInode(ino), these are pending calls too: getattr() of ino, a
  // create() in ino, and for inode 42 an unlink() or rename() of "child".
  // Call it after the Hello exchange.
  void pendInode(uint64_t ino) {
    std::lock_guard guard{mutex_};
    pendedInodes_.insert(ino);
  }

  bool waitForPendingCalls(
      size_t count,
      std::chrono::milliseconds timeout = 10s) {
    std::unique_lock lock{mutex_};
    return pendingCallsCondition_.wait_for(
        lock, timeout, [&] { return pendingCalls_.size() >= count; });
  }

  void completePendingCall(size_t index) {
    takePendingCall(index).setValue();
  }

  // Fulfils every open call, oldest first.
  void completePendingCalls() {
    std::vector<folly::Promise<folly::Unit>> calls;
    {
      std::lock_guard guard{mutex_};
      for (auto& call : pendingCalls_) {
        if (call) {
          calls.push_back(std::move(*call));
          call.reset();
        }
      }
    }
    for (auto& call : calls) {
      call.setValue();
    }
  }

  void failPendingCall(size_t index, folly::exception_wrapper error) {
    takePendingCall(index).setException(std::move(error));
  }

  // Breaks the call's promise.
  void dropPendingCall(size_t index) {
    takePendingCall(index);
  }

  // Breaks every open promise and stops pending: later calls answer at once.
  // For TearDown().
  void dropPendingCalls() {
    // Declared before the lock, so that the promises break after it is
    // released.
    std::vector<std::optional<folly::Promise<folly::Unit>>> calls;
    std::lock_guard guard{mutex_};
    pendingCallsDropped_ = true;
    calls.swap(pendingCalls_);
  }

 private:
  bool pends(InodeNumber ino) {
    std::lock_guard guard{mutex_};
    return ino == InodeNumber{kPendingInode} ||
        pendedInodes_.contains(ino.get());
  }

  // Answers `value` once the test completes the call.
  template <typename T>
  ImmediateFuture<T> pending(T value) {
    std::unique_lock lock{mutex_};
    if (pendingCallsDropped_) {
      return ImmediateFuture<T>{std::move(value)};
    }
    auto future =
        pendingCalls_.emplace_back(std::in_place).value().getSemiFuture();
    lock.unlock();
    pendingCallsCondition_.notify_all();
    return std::move(future).deferValue(
        [value = std::move(value)](folly::Unit) mutable {
          return std::move(value);
        });
  }

  // The promise is fulfilled after mutex_ is released, because what the
  // channel does next can call this mock again.
  folly::Promise<folly::Unit> takePendingCall(size_t index) {
    std::lock_guard guard{mutex_};
    auto promise = std::move(pendingCalls_.at(index).value());
    pendingCalls_.at(index).reset();
    return promise;
  }

  CreateRes createChild(InodeNumber parent, mode_t mode) {
    if (parent != InodeNumber{1}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    std::lock_guard guard{mutex_};
    child_.st_mode = mode;
    return CreateRes{InodeNumber{42}, child_, root_};
  }

  RemoveRes removeChild(InodeNumber parent, const PathComponent& name) {
    if (parent != InodeNumber{1} || name == PathComponent{"missing"}) {
      throw std::system_error(ENOENT, std::generic_category());
    }
    std::lock_guard guard{mutex_};
    return RemoveRes{child_, root_};
  }

  [[noreturn]] static void unsupported() {
    throw std::system_error(ENOTSUP, std::generic_category());
  }

  // The values with the longest encodings a struct stat has on the wire.
  static struct stat largeAttributes() {
    struct stat attributes{};
    attributes.st_mode = S_IFREG | 07777;
    attributes.st_nlink = std::numeric_limits<nlink_t>::max();
    attributes.st_uid = std::numeric_limits<uid_t>::max();
    attributes.st_gid = std::numeric_limits<gid_t>::max();
    attributes.st_size = std::numeric_limits<off_t>::max();
    attributes.st_blocks = std::numeric_limits<blkcnt_t>::max() / 512;
    attributes.st_atimespec = timespec{-1, 999'999'999};
    attributes.st_mtimespec = attributes.st_atimespec;
    attributes.st_ctimespec = attributes.st_atimespec;
    return attributes;
  }

  ReaddirRes scriptedPage_{{}, 0, false};
  ReaddirRes lastReaddirPage_{{}, 0, false};
  size_t lastReaddirPageSize_{0};
  std::mutex mutex_;
  std::optional<FetchInfo> getattrFetch_;
  std::vector<std::string> getattrThreads_;
  std::condition_variable reclaimedCondition_;
  std::condition_variable blockedGetattrsCondition_;
  bool blockedGetattrsReleased_{false};
  std::condition_variable blockedReclaimsCondition_;
  size_t blockedReclaimsStarted_{0};
  bool blockedReclaimsReleased_{false};
  std::condition_variable pendingCallsCondition_;
  std::vector<std::optional<folly::Promise<folly::Unit>>> pendingCalls_;
  bool pendingCallsDropped_{false};
  std::set<uint64_t> pendedInodes_;
  struct stat root_{};
  struct stat child_{};
  struct stat overwritten_{};
  int renames_{0};
  int rmdirs_{0};
  std::string contents_{"hello fskit\n"};
  std::vector<std::pair<uint64_t, uint64_t>> reclaimed_;
  std::atomic<int> creates_{0};
  std::atomic<int> unlinks_{0};
};

void writeAll(int fd, std::span<const uint8_t> bytes) {
  size_t offset = 0;
  while (offset < bytes.size()) {
    const auto result =
        ::write(fd, bytes.data() + offset, bytes.size() - offset);
    ASSERT_GT(result, 0);
    offset += static_cast<size_t>(result);
  }
}

bool readAll(int fd, std::span<uint8_t> bytes) {
  size_t offset = 0;
  while (offset < bytes.size()) {
    const auto result =
        ::read(fd, bytes.data() + offset, bytes.size() - offset);
    if (result == 0) {
      return false;
    }
    EXPECT_GT(result, 0);
    if (result < 0) {
      return false;
    }
    offset += static_cast<size_t>(result);
  }
  return true;
}

// Whether `fd` has a frame to read, or reached EOF, within `timeout`.
bool isReadable(int fd, std::chrono::milliseconds timeout) {
  pollfd descriptor{.fd = fd, .events = POLLIN, .revents = 0};
  return ::poll(&descriptor, 1, static_cast<int>(timeout.count())) > 0;
}

std::vector<uint8_t> makeFrame(
    fskit::rpc::Opcode opcode,
    uint64_t requestId,
    std::string_view payload = {},
    std::string_view raw = {},
    fskit::rpc::FrameKind kind = fskit::rpc::FrameKind::Request) {
  const auto header = fskit::rpc::encodeFrameHeader(
      fskit::rpc::FrameHeader{
          .kind = kind,
          .opcode = opcode,
          .requestId = requestId,
          .payloadLength = static_cast<uint32_t>(payload.size()),
          .rawLength = static_cast<uint32_t>(raw.size()),
      });
  std::vector<uint8_t> frame(header.begin(), header.end());
  frame.insert(frame.end(), payload.begin(), payload.end());
  frame.insert(frame.end(), raw.begin(), raw.end());
  return frame;
}

struct Response {
  fskit::rpc::FrameHeader header;
  std::string payload;
  std::string raw;
};

Response readResponse(int fd) {
  std::array<uint8_t, fskit::rpc::kFrameHeaderSize> headerBytes;
  EXPECT_TRUE(readAll(fd, headerBytes));
  const auto decoded = fskit::rpc::decodeFrameHeader(headerBytes);
  EXPECT_TRUE(decoded.hasValue);
  std::string payload(decoded.header.payloadLength, '\0');
  if (!payload.empty()) {
    EXPECT_TRUE(readAll(
        fd,
        std::span<uint8_t>{
            reinterpret_cast<uint8_t*>(payload.data()), payload.size()}));
  }
  std::string raw(decoded.header.rawLength, '\0');
  if (!raw.empty()) {
    EXPECT_TRUE(readAll(
        fd,
        std::span<uint8_t>{
            reinterpret_cast<uint8_t*>(raw.data()), raw.size()}));
  }
  return Response{decoded.header, std::move(payload), std::move(raw)};
}

} // namespace

class FSKitRpcChannelTest : public ::testing::Test {
 protected:
  void SetUp() override {
    setUpChannel(std::make_unique<MetadataDispatcher>());
  }

  void setUpChannel(std::unique_ptr<MetadataDispatcher> dispatcher) {
    int sockets[2];
    ASSERT_EQ(0, socketpair(AF_UNIX, SOCK_STREAM, 0, sockets));
    dispatcher_ = dispatcher.get();
    daemonFd_ = sockets[0];
    channel_.reset(new FSKitRpcChannel(
        folly::File{sockets[0], true},
        std::move(dispatcher),
        std::make_shared<ProcessInfoCache>(),
        peerTimeout_,
        maximumInFlightRequests_));
    clientSocket_ = folly::File{sockets[1], true};
    stopFuture_.emplace(channel_->initialize().get());
  }

  void TearDown() override {
    // A test that failed half way can leave calls blocked or pending in the
    // mock. The session would then never end, and the wait below would time
    // out.
    if (channel_ && dispatcher_) {
      dispatcher_->releaseBlockedGetattrs();
      dispatcher_->releaseBlockedReclaims();
      dispatcher_->dropPendingCalls();
    }
    clientSocket_.close();
    if (stopFuture_) {
      std::move(*stopFuture_).get(10s);
    }
    channel_.reset();
  }

  FsStopDataPtr waitForStop() {
    auto stopData = std::move(*stopFuture_).get(10s);
    stopFuture_.reset();
    return stopData;
  }

  // Replaces the channel with the one built from the takeover data, as the
  // next daemon does, or recover() after a failed takeover, and starts it.
  folly::Future<FsChannel::StopFuture> startFromTakeover(
      FSKitChannelData takeoverData) {
    channel_.reset();
    auto dispatcher = std::make_unique<MetadataDispatcher>();
    dispatcher_ = dispatcher.get();
    daemonFd_ = takeoverData.fd.fd();
    channel_.reset(new FSKitRpcChannel(
        std::move(takeoverData.fd),
        std::move(dispatcher),
        std::make_shared<ProcessInfoCache>(),
        peerTimeout_,
        maximumInFlightRequests_,
        FSKitRpcChannel::TakeoverState{
            takeoverData.protocolVersion,
            takeoverData.features,
            std::move(takeoverData.unreadBytes),
            takeoverData.invalidationSequences,
            takeoverData.limits}));
    return channel_->initialize();
  }

  void resumeFromTakeover(FSKitChannelData takeoverData) {
    stopFuture_.emplace(startFromTakeover(std::move(takeoverData)).get());
  }

  // Waits for the session to stop for a takeover and takes the data that the
  // next channel starts from. A session that doesn't stop fails the test
  // instead of blocking it.
  void handOff(FSKitChannelData& takeoverData) {
    takeoverData =
        std::get<FSKitChannelData>(waitForStop()->extractTakeoverInfo());
    ASSERT_TRUE(takeoverData.fd);
  }

  // Writes `bytes` behind a one-way Reclaim that holds the reader, and asks
  // for the stop while the Reclaim runs, so that the reader stops with
  // `bytes` in its buffer. All of it fits the client socket's 8 KiB send
  // buffer, so the one write queues it whole and the reader receives it with
  // the Reclaim.
  void stopWithBuffered(
      std::span<const uint8_t> bytes,
      FSKitChannelData& takeoverData) {
    fskit::rpc::v1::ReclaimRequest reclaim;
    auto* reference = reclaim.add_references();
    reference->set_inode(kBlockedReclaimInode);
    reference->set_count(1);
    auto frames =
        makeFrame(fskit::rpc::Opcode::Reclaim, 0, reclaim.SerializeAsString());
    frames.insert(frames.end(), bytes.begin(), bytes.end());
    ASSERT_LT(frames.size(), 8u << 10);
    writeAll(clientSocket_.fd(), frames);
    ASSERT_TRUE(dispatcher_->waitForBlockedReclaim());
    ASSERT_TRUE(channel_->takeoverStop());
    dispatcher_->releaseBlockedReclaims();
    ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  }

  // Reads invalidation batches until one ends at `last`, and checks that
  // their sequences run on from `first`. A channel that sends nothing fails
  // the test instead of blocking it.
  void readInvalidations(uint64_t first, uint64_t last) {
    auto expected = first;
    while (expected <= last) {
      ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
      const auto notification = readResponse(clientSocket_.fd());
      ASSERT_EQ(
          fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);
      fskit::rpc::v1::InvalidationBatch batch;
      ASSERT_TRUE(batch.ParseFromString(notification.payload));
      for (const auto& invalidation : batch.invalidations()) {
        ASSERT_EQ(expected++, invalidation.sequence());
      }
    }
  }

  // Returns once the reader has read every frame written before. The reader
  // runs a one-way Reclaim itself, in order, so it has read those frames once
  // the dispatcher has the Reclaim written behind them.
  void waitForFramesRead() {
    fskit::rpc::v1::ReclaimRequest reclaim;
    auto* reference = reclaim.add_references();
    reference->set_inode(kReadMarkInode);
    reference->set_count(++readMarks_);
    writeAll(
        clientSocket_.fd(),
        makeFrame(fskit::rpc::Opcode::Reclaim, 0, reclaim.SerializeAsString()));
    ASSERT_TRUE(dispatcher_->waitForReclaim(kReadMarkInode, readMarks_));
  }

  void waitForInFlightWaiter() {
    const auto deadline = std::chrono::steady_clock::now() + 10s;
    while (!channel_->inFlightWaiter_.load()) {
      ASSERT_LT(std::chrono::steady_clock::now(), deadline)
          << "session did not start waiting for in-flight requests";
      /* sleep override */ std::this_thread::sleep_for(1ms);
    }
  }

  std::string helloPayload() {
    fskit::rpc::v1::HelloRequest hello;
    hello.set_minimum_version(1);
    hello.set_maximum_version(1);
    hello.set_features(
        fskit::rpc::kFeatureInvalidationAcks |
        fskit::rpc::kFeatureMutationDeadlines);
    hello.set_maximum_frame_bytes(fskit::rpc::kMaximumFrameBytes);
    hello.set_maximum_read_bytes(fskit::rpc::kMaximumReadBytes);
    hello.set_maximum_write_bytes(fskit::rpc::kMaximumWriteBytes);
    return hello.SerializeAsString();
  }

  void completeHello(uint64_t requestId = 1) {
    const auto frame =
        makeFrame(fskit::rpc::Opcode::Hello, requestId, helloPayload());
    writeAll(clientSocket_.fd(), frame);
    const auto response = readResponse(clientSocket_.fd());
    ASSERT_EQ(requestId, response.header.requestId);
    ASSERT_EQ(0, response.header.error);
  }

  void sendAcknowledgement(
      fskit::rpc::Opcode opcode,
      std::string_view payload) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            opcode, 0, payload, {}, fskit::rpc::FrameKind::Acknowledgement));
  }

  void sendInvalidationAck(uint64_t sequence) {
    fskit::rpc::v1::InvalidationAck acknowledgement;
    acknowledgement.set_highest_contiguous_sequence(sequence);
    sendAcknowledgement(
        fskit::rpc::Opcode::InvalidationAck,
        acknowledgement.SerializeAsString());
  }

  std::chrono::nanoseconds peerTimeout_{1min};
  // More than any test keeps in flight, unless its fixture lowers it.
  size_t maximumInFlightRequests_{128};
  folly::File clientSocket_;
  // The channel's end of the socket; the channel owns it.
  int daemonFd_{-1};
  // The Reclaims that waitForFramesRead() has written.
  uint64_t readMarks_{0};
  MetadataDispatcher* dispatcher_;
  std::unique_ptr<FSKitRpcChannel, FsChannelDeleter> channel_;
  std::optional<FsChannel::StopFuture> stopFuture_;
};

namespace {

class FSKitRpcChannelTimeoutTest : public FSKitRpcChannelTest {
 protected:
  FSKitRpcChannelTimeoutTest() {
    peerTimeout_ = 250ms;
  }
};

// A configured limit of zero selects the 80-request minimum.
class FSKitRpcChannelLimitTest : public FSKitRpcChannelTest {
 protected:
  FSKitRpcChannelLimitTest() {
    maximumInFlightRequests_ = 0;
  }
};

template <typename T>
int systemErrorCode(const folly::Try<T>& result) {
  const auto* error =
      result.template tryGetExceptionObject<std::system_error>();
  return error ? error->code().value() : 0;
}

// The value of a daemon counter, after publishing this process's stats.
int64_t counter(MetadataDispatcher& dispatcher, std::string_view name) {
  dispatcher.getStats()->flush();
  return fb303::ServiceData::get()->getCounterIfExists(name).value_or(0);
}

TEST_F(FSKitRpcChannelTest, fragmentedHelloNegotiatesVersionAndLimits) {
  const auto frame = makeFrame(fskit::rpc::Opcode::Hello, 7, helloPayload());
  writeAll(clientSocket_.fd(), std::span<const uint8_t>{frame}.first(5));
  writeAll(clientSocket_.fd(), std::span<const uint8_t>{frame}.subspan(5));

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(fskit::rpc::FrameKind::Response, response.header.kind);
  EXPECT_EQ(fskit::rpc::Opcode::Hello, response.header.opcode);
  EXPECT_EQ(7, response.header.requestId);
  EXPECT_EQ(0, response.header.error);
  fskit::rpc::v1::HelloResponse hello;
  ASSERT_TRUE(hello.ParseFromString(response.payload));
  EXPECT_EQ(fskit::rpc::kProtocolVersion, hello.version());
  EXPECT_EQ(fskit::rpc::kMaximumFrameBytes, hello.maximum_frame_bytes());
  EXPECT_EQ(fskit::rpc::kMaximumReadBytes, hello.maximum_read_bytes());
  EXPECT_EQ(fskit::rpc::kMaximumWriteBytes, hello.maximum_write_bytes());
  EXPECT_EQ(
      fskit::rpc::kFeatureInvalidationAcks |
          fskit::rpc::kFeatureMutationDeadlines,
      hello.features());
}

TEST_F(FSKitRpcChannelTest, coalescedPipelinedPingsUseRequestIds) {
  completeHello();
  const auto first = makeFrame(fskit::rpc::Opcode::Ping, 11);
  const auto second = makeFrame(fskit::rpc::Opcode::Ping, 12);
  std::vector<uint8_t> requests(first);
  requests.insert(requests.end(), second.begin(), second.end());

  writeAll(clientSocket_.fd(), requests);

  const auto firstResponse = readResponse(clientSocket_.fd());
  const auto secondResponse = readResponse(clientSocket_.fd());
  EXPECT_EQ(0, firstResponse.header.error);
  EXPECT_EQ(0, secondResponse.header.error);
  EXPECT_EQ(
      (std::set<uint64_t>{11, 12}),
      (std::set<uint64_t>{
          firstResponse.header.requestId, secondResponse.header.requestId}));
}

using Replies = std::set<std::pair<uint64_t, uint32_t>>;

// The request ID and the error of each of the next `count` replies. A reply
// that does not come fails the test instead of blocking it.
Replies readReplies(int fd, int count) {
  Replies replies;
  for (int reply = 0; reply < count; ++reply) {
    if (!isReadable(fd, 10s)) {
      ADD_FAILURE() << "reply " << reply << " did not arrive";
      break;
    }
    const auto response = readResponse(fd);
    replies.emplace(response.header.requestId, response.header.error);
  }
  return replies;
}

// The tests below send a second Hello where they need a frame with a payload.
// The channel answers it with EALREADY once it has parsed and checked the
// payload, and with EPROTO when the payload is damaged.

TEST_F(FSKitRpcChannelTest, frameWrittenOneByteAtATimeIsServed) {
  completeHello();
  const auto frame = makeFrame(fskit::rpc::Opcode::Hello, 7, helloPayload());

  for (const auto& byte : frame) {
    writeAll(clientSocket_.fd(), std::span<const uint8_t>{&byte, 1});
  }

  EXPECT_EQ((Replies{{7, EALREADY}}), readReplies(clientSocket_.fd(), 1));
}

TEST_F(FSKitRpcChannelTest, payloadWrittenAfterAPauseIsServed) {
  completeHello();
  const auto frame = makeFrame(fskit::rpc::Opcode::Hello, 7, helloPayload());
  const std::span<const uint8_t> bytes{frame};

  writeAll(clientSocket_.fd(), bytes.first(fskit::rpc::kFrameHeaderSize));
  // By now the channel has the header and has found nothing behind it. A
  // frame that is not complete gets no reply.
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 100ms));
  writeAll(clientSocket_.fd(), bytes.subspan(fskit::rpc::kFrameHeaderSize));

  EXPECT_EQ((Replies{{7, EALREADY}}), readReplies(clientSocket_.fd(), 1));
}

TEST_F(FSKitRpcChannelTest, frameBehindAPayloadInOneWriteIsServed) {
  completeHello();
  auto frames = makeFrame(fskit::rpc::Opcode::Hello, 11, helloPayload());
  const auto ping = makeFrame(fskit::rpc::Opcode::Ping, 12);
  frames.insert(frames.end(), ping.begin(), ping.end());

  writeAll(clientSocket_.fd(), frames);

  EXPECT_EQ(
      (Replies{{11, EALREADY}, {12, 0}}), readReplies(clientSocket_.fd(), 2));
}

TEST_F(FSKitRpcChannelTest, payloadLargerThanTheReadBufferIsReadInPieces) {
  completeHello();
  // 48 KiB of an unknown field (number 1000, length-delimited), then the
  // Hello fields. The parser finds the Hello fields only if exactly the bytes
  // of the unknown field are in front of them.
  std::string payload{"\xc2\x3e\x80\x80\x03"};
  for (size_t index = 0; index < (48 << 10); ++index) {
    payload.push_back(static_cast<char>(index % 251));
  }
  payload += helloPayload();
  auto frames = makeFrame(fskit::rpc::Opcode::Hello, 21, payload);
  const auto ping = makeFrame(fskit::rpc::Opcode::Ping, 22);
  frames.insert(frames.end(), ping.begin(), ping.end());
  const std::span<const uint8_t> bytes{frames};

  // Pieces smaller and larger than the channel's 16 KiB read buffer. The last
  // one has the end of the payload and the Ping.
  size_t sent = 0;
  for (const auto piece : std::array<size_t, 4>{100, 7000, 30000, 5}) {
    writeAll(clientSocket_.fd(), bytes.subspan(sent, piece));
    sent += piece;
    // Lets the channel take this piece before the next one arrives.
    EXPECT_FALSE(isReadable(clientSocket_.fd(), 20ms));
  }
  writeAll(clientSocket_.fd(), bytes.subspan(sent));

  EXPECT_EQ(
      (Replies{{21, EALREADY}, {22, 0}}), readReplies(clientSocket_.fd(), 2));
}

TEST_F(FSKitRpcChannelTest, streamEndInsideAFrameEndsTheSession) {
  completeHello();
  const auto frame = makeFrame(fskit::rpc::Opcode::Hello, 7, helloPayload());

  writeAll(
      clientSocket_.fd(),
      std::span<const uint8_t>{frame}.first(frame.size() - 1));
  clientSocket_.close();

  auto stopData = std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
  EXPECT_TRUE(stopData->isUnmounted());
}

TEST_F(FSKitRpcChannelTest, unmountEndsASessionThatWaitsForAFrame) {
  for (int round = 0; round < 300; ++round) {
    if (round != 0) {
      TearDown();
      SetUp();
    }
    // The session thread goes back to wait for the next frame while the
    // reply to Hello is on its way.
    completeHello();

    std::move(channel_->unmount(UnmountOptions{})).get(10s);

    auto stopData = std::move(*stopFuture_).get(10s);
    stopFuture_.reset();
    ASSERT_TRUE(stopData->isUnmounted());
  }
}

// Sends Pings and reads no reply, until the channel has taken no byte for a
// second. By then its socket is full of replies, and one of its threads
// sleeps in a send.
void sendPingsUntilTheChannelStalls(int fd) {
  for (uint64_t requestId = 100; requestId < 1'000'000; ++requestId) {
    const auto ping = makeFrame(fskit::rpc::Opcode::Ping, requestId);
    std::span<const uint8_t> rest{ping};
    while (!rest.empty()) {
      // On macOS send() waits for room even with MSG_DONTWAIT, so each send
      // follows a poll() that saw room.
      pollfd descriptor{.fd = fd, .events = POLLOUT, .revents = 0};
      if (::poll(&descriptor, 1, 1000) == 0) {
        return;
      }
      const auto sent = ::send(fd, rest.data(), rest.size(), 0);
      ASSERT_GT(sent, 0);
      rest = rest.subspan(static_cast<size_t>(sent));
    }
  }
  FAIL() << "the channel never stopped taking Pings";
}

TEST_F(FSKitRpcChannelTest, unmountAfterPeerShutdownEndsABlockedSend) {
  completeHello();
  ASSERT_NO_FATAL_FAILURE(sendPingsUntilTheChannelStalls(clientSocket_.fd()));
  // On macOS this does not wake the blocked send, and from here on a
  // shutdown(SHUT_RDWR) of the channel's socket fails with ENOTCONN.
  ASSERT_EQ(0, ::shutdown(clientSocket_.fd(), SHUT_RDWR));

  std::move(channel_->unmount(UnmountOptions{})).get(10s);

  auto stopData = std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
  EXPECT_TRUE(stopData->isUnmounted());
}

TEST_F(FSKitRpcChannelTest, rejectsRequestsBeforeHello) {
  const auto frame = makeFrame(fskit::rpc::Opcode::Ping, 9);

  writeAll(clientSocket_.fd(), frame);

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(9, response.header.requestId);
  EXPECT_EQ(EPROTO, response.header.error);
}

class FSKitRpcChannelWithoutDispatcherTest : public FSKitRpcChannelTest {
 protected:
  void SetUp() override {
    setUpChannel(nullptr);
  }
};

TEST_F(FSKitRpcChannelWithoutDispatcherTest, getattrReturnsNotSupported) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest request;
  request.set_inode(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 2, request.SerializeAsString()));
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(2, response.header.requestId);
  EXPECT_EQ(EOPNOTSUPP, response.header.error);
}

TEST_F(FSKitRpcChannelTest, reclaimWithARequestIdIsAnswered) {
  completeHello();
  fskit::rpc::v1::ReclaimRequest reclaimRequest;
  auto* reference = reclaimRequest.add_references();
  reference->set_inode(42);
  reference->set_count(3);

  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Reclaim, 13, reclaimRequest.SerializeAsString()));

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(13, response.header.requestId);
  EXPECT_EQ(0, response.header.error);
  EXPECT_TRUE(response.payload.empty());
  EXPECT_TRUE(dispatcher_->waitForReclaim(42, 3));
}

TEST_F(FSKitRpcChannelTest, lookupReplyCarriesTheStoredName) {
  completeHello();
  const auto lookup = [&](uint64_t requestId, const std::string& name) {
    fskit::rpc::v1::LookupRequest request;
    request.set_parent_inode(1);
    request.set_name(name);
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::Lookup,
            requestId,
            request.SerializeAsString()));
    const auto frame = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, frame.header.error);
    fskit::rpc::v1::LookupResponse response;
    EXPECT_TRUE(response.ParseFromString(frame.payload));
    return response;
  };

  EXPECT_EQ("child", lookup(10, "CHILD").name());
  // The requested name is the stored one, so the reply leaves it out.
  EXPECT_EQ("", lookup(11, "child").name());
}

TEST_F(FSKitRpcChannelTest, verifyRootReturnsTheRootAttributes) {
  completeHello();
  fskit::rpc::v1::VerifyRootRequest request;
  request.set_root_inode(1);

  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::VerifyRoot, 10, request.SerializeAsString()));

  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::VerifyRootResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(1, response.attributes().inode());
  EXPECT_EQ(fskit::rpc::v1::FILE_TYPE_DIRECTORY, response.attributes().type());
}

TEST_F(FSKitRpcChannelTest, metadataOperationsAndBatchedReclaim) {
  completeHello();

  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes,
          10,
          getattrRequest.SerializeAsString()));
  auto getattrFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, getattrFrame.header.error);
  fskit::rpc::v1::GetAttributesResponse getattrResponse;
  ASSERT_TRUE(getattrResponse.ParseFromString(getattrFrame.payload));
  EXPECT_EQ(
      fskit::rpc::v1::FILE_TYPE_DIRECTORY, getattrResponse.attributes().type());

  fskit::rpc::v1::LookupRequest lookupRequest;
  lookupRequest.set_parent_inode(1);
  lookupRequest.set_name("child");
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Lookup, 11, lookupRequest.SerializeAsString()));
  auto lookupFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, lookupFrame.header.error);
  fskit::rpc::v1::LookupResponse lookupResponse;
  ASSERT_TRUE(lookupResponse.ParseFromString(lookupFrame.payload));
  EXPECT_EQ(42, lookupResponse.attributes().inode());
  EXPECT_EQ(1, lookupResponse.reference_count());

  fskit::rpc::v1::SetAttributesRequest setattrRequest;
  setattrRequest.set_inode(42);
  setattrRequest.mutable_attributes()->set_mode(0600);
  setattrRequest.mutable_attributes()->set_size(7);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::SetAttributes,
          12,
          setattrRequest.SerializeAsString()));
  auto setattrFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, setattrFrame.header.error);
  fskit::rpc::v1::SetAttributesResponse setattrResponse;
  ASSERT_TRUE(setattrResponse.ParseFromString(setattrFrame.payload));
  EXPECT_EQ(0100600, setattrResponse.attributes().mode());
  EXPECT_EQ(7, setattrResponse.attributes().size());

  fskit::rpc::v1::ReclaimRequest reclaimRequest;
  auto* reference = reclaimRequest.add_references();
  reference->set_inode(42);
  reference->set_count(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Reclaim, 0, reclaimRequest.SerializeAsString()));
  EXPECT_TRUE(dispatcher_->waitForReclaim(42, 1));
}

TEST_F(FSKitRpcChannelTest, requestsFetchAsTheFileSystem) {
  completeHello();
  const auto expectFetch = [&](std::string_view detail) {
    const auto fetch = dispatcher_->getattrFetch();
    ASSERT_TRUE(fetch.has_value());
    EXPECT_EQ(ObjectFetchContext::Cause::Fs, fetch->cause);
    EXPECT_EQ(kDefaultFsImportPriority, fetch->priority);
    EXPECT_EQ(detail, fetch->detail);
  };

  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes,
          10,
          getattrRequest.SerializeAsString()));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  ASSERT_NO_FATAL_FAILURE(expectFetch("fskit_getattr"));

  fskit::rpc::v1::ReadRequest readRequest;
  readRequest.set_inode(42);
  readRequest.set_size(5);
  readRequest.set_requested_attributes(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Read, 11, readRequest.SerializeAsString()));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  ASSERT_NO_FATAL_FAILURE(expectFetch("fskit_read"));

  fskit::rpc::v1::WriteRequest writeRequest;
  writeRequest.set_inode(42);
  writeRequest.set_requested_attributes(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Write,
          12,
          writeRequest.SerializeAsString(),
          "bye"));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  ASSERT_NO_FATAL_FAILURE(expectFetch("fskit_write"));
}

TEST_F(FSKitRpcChannelTest, lookupOfMissingNameRepliesEnoent) {
  completeHello();

  fskit::rpc::v1::LookupRequest lookupRequest;
  lookupRequest.set_parent_inode(1);
  lookupRequest.set_name("absent");
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Lookup, 11, lookupRequest.SerializeAsString()));
  auto lookupFrame = readResponse(clientSocket_.fd());
  EXPECT_EQ(11, lookupFrame.header.requestId);
  EXPECT_EQ(ENOENT, lookupFrame.header.error);
  EXPECT_TRUE(lookupFrame.payload.empty());
}

TEST_F(FSKitRpcChannelTest, reclaimWhileDispatchThreadsAreBusy) {
  completeHello();
  // Hold the 16 dispatch threads and queue 84 requests behind them. That is
  // under the fixture's limit, so the reader keeps reading.
  constexpr uint64_t kRequests = 100;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kBlockedInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= kRequests; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
  }
  fskit::rpc::v1::ReclaimRequest reclaimRequest;
  auto* reference = reclaimRequest.add_references();
  reference->set_inode(42);
  reference->set_count(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Reclaim, 0, reclaimRequest.SerializeAsString()));

  EXPECT_TRUE(dispatcher_->waitForReclaim(42, 1));
  dispatcher_->releaseBlockedGetattrs();
  for (uint64_t requestId = 1; requestId <= kRequests; ++requestId) {
    EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  }
}

TEST_F(FSKitRpcChannelTest, queueWaitIsRecorded) {
  completeHello();
  const auto countBefore = counter(*dispatcher_, "fskit.rpc.queue_us.count");
  // Reclaims with request IDs run on the dispatch pool and reply without
  // queuing continuations, so only the Ping adds a sample after release.
  constexpr uint64_t kDispatchThreads = 16;
  fskit::rpc::v1::ReclaimRequest reclaim;
  auto* reference = reclaim.add_references();
  reference->set_inode(kBlockedReclaimInode);
  reference->set_count(1);
  const auto payload = reclaim.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= kDispatchThreads; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(fskit::rpc::Opcode::Reclaim, requestId, payload));
  }
  ASSERT_TRUE(dispatcher_->waitForBlockedReclaim(kDispatchThreads));
  const auto countBeforePing =
      counter(*dispatcher_, "fskit.rpc.queue_us.count");
  ASSERT_EQ(kDispatchThreads, countBeforePing - countBefore);
  const auto sumBeforePing = counter(*dispatcher_, "fskit.rpc.queue_us.sum");

  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 100));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());

  /* sleep override */ std::this_thread::sleep_for(250ms);
  dispatcher_->releaseBlockedReclaims();
  for (uint64_t reply = 0; reply < kDispatchThreads + 1; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  }

  EXPECT_EQ(
      1, counter(*dispatcher_, "fskit.rpc.queue_us.count") - countBeforePing);
  EXPECT_GE(
      counter(*dispatcher_, "fskit.rpc.queue_us.sum") - sumBeforePing, 50'000);
}

TEST_F(FSKitRpcChannelLimitTest, readerStopsAtTheInFlightLimit) {
  completeHello();
  constexpr uint64_t kLimit = 80;
  constexpr uint64_t kPingId = 100;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kBlockedInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  std::set<uint64_t> expectedReplies{kPingId};
  for (uint64_t requestId = 1; requestId <= kLimit; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
    expectedReplies.insert(requestId);
  }
  const auto sendReclaim = [&](uint64_t count) {
    fskit::rpc::v1::ReclaimRequest reclaimRequest;
    auto* reference = reclaimRequest.add_references();
    reference->set_inode(42);
    reference->set_count(count);
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::Reclaim,
            0,
            reclaimRequest.SerializeAsString()));
  };
  // The reader gets to this Reclaim, so 80 requests in flight do not stop it.
  sendReclaim(1);
  ASSERT_TRUE(dispatcher_->waitForReclaim(42, 1));

  // The Ping is the 81st request. The reader holds it and reads nothing
  // behind it.
  constexpr std::string_view kLimitWaits = "fskit.rpc.inflight_limit_waits.sum";
  const auto waitsBefore = counter(*dispatcher_, kLimitWaits);
  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, kPingId));
  sendReclaim(2);
  const auto deadline = std::chrono::steady_clock::now() + 10s;
  while (counter(*dispatcher_, kLimitWaits) == waitsBefore) {
    ASSERT_LT(std::chrono::steady_clock::now(), deadline)
        << "reader did not reach the in-flight limit";
    ASSERT_FALSE(dispatcher_->waitForReclaim(42, 2, 10ms));
  }
  EXPECT_FALSE(dispatcher_->waitForReclaim(42, 2, 250ms));
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 0ms));

  dispatcher_->releaseBlockedGetattrs();
  std::set<uint64_t> replies;
  for (size_t reply = 0; reply < expectedReplies.size(); ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    const auto response = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, response.header.error);
    replies.insert(response.header.requestId);
  }
  EXPECT_EQ(expectedReplies, replies);
  EXPECT_TRUE(dispatcher_->waitForReclaim(42, 2));
  EXPECT_EQ(1, counter(*dispatcher_, kLimitWaits) - waitsBefore);
}

TEST_F(FSKitRpcChannelTest, dispatchCountsReadyAndPendingResults) {
  completeHello();
  const auto immediateBefore =
      counter(*dispatcher_, "fskit.rpc.dispatch_immediate.sum");
  const auto deferredBefore =
      counter(*dispatcher_, "fskit.rpc.dispatch_deferred.sum");
  fskit::rpc::v1::GetAttributesRequest ready;
  ready.set_inode(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, ready.SerializeAsString()));
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);

  fskit::rpc::v1::GetAttributesRequest pending;
  pending.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 11, pending.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  dispatcher_->completePendingCall(0);
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);

  const auto immediate =
      counter(*dispatcher_, "fskit.rpc.dispatch_immediate.sum") -
      immediateBefore;
  const auto deferred =
      counter(*dispatcher_, "fskit.rpc.dispatch_deferred.sum") - deferredBefore;
  EXPECT_EQ(2, immediate + deferred);
  EXPECT_GE(deferred, 1);
  // Debug and sanitizer builds defer every ImmediateFuture.
  if (!folly::kIsDebug && !folly::kIsSanitize) {
    EXPECT_EQ(1, immediate);
  }
}

TEST_F(FSKitRpcChannelTest, pendingFailuresBecomeErrorReplies) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kPendingInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  // One at a time, so that pending call N is request N + 1.
  for (uint64_t requestId = 1; requestId <= 3; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
    ASSERT_TRUE(dispatcher_->waitForPendingCalls(requestId));
  }
  dispatcher_->failPendingCall(
      0,
      folly::make_exception_wrapper<std::system_error>(
          ESTALE, std::generic_category()));
  struct NonStdException {};
  dispatcher_->failPendingCall(
      1, folly::make_exception_wrapper<NonStdException>());
  dispatcher_->dropPendingCall(2);

  std::map<uint64_t, uint32_t> errors;
  for (int reply = 0; reply < 3; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    const auto response = readResponse(clientSocket_.fd());
    errors[response.header.requestId] = response.header.error;
  }
  const std::map<uint64_t, uint32_t> expected{{1, ESTALE}, {2, EIO}, {3, EIO}};
  EXPECT_EQ(expected, errors);

  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 4));
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto ping = readResponse(clientSocket_.fd());
  EXPECT_EQ(4, ping.header.requestId);
  EXPECT_EQ(0, ping.header.error);
}

TEST_F(FSKitRpcChannelTest, undeliveredLookupReplyReturnsItsReference) {
  completeHello();
  fskit::rpc::v1::LookupRequest lookupRequest;
  lookupRequest.set_parent_inode(1);
  lookupRequest.set_name("pending");
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Lookup, 11, lookupRequest.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));

  // The extension goes away while the lookup waits, so the reference that
  // the reply carries never reaches it.
  clientSocket_.close();
  dispatcher_->completePendingCall(0);
  std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
  const auto reclaims = dispatcher_->reclaims();
  EXPECT_EQ(
      1,
      std::count(
          reclaims.begin(),
          reclaims.end(),
          std::pair<uint64_t, uint64_t>{42, 1}));
}

TEST_F(FSKitRpcChannelTest, pendingReadKeepsItsDataUntilTheReply) {
  completeHello();
  fskit::rpc::v1::ReadRequest readRequest;
  readRequest.set_inode(kPendingInode);
  readRequest.set_size(5);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Read, 12, readRequest.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  dispatcher_->completePendingCall(0);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto readFrame = readResponse(clientSocket_.fd());
  EXPECT_EQ(0, readFrame.header.error);
  EXPECT_EQ("hello", readFrame.raw);
}

TEST_F(FSKitRpcChannelTest, pendingReadLinkStatsAfterTheTarget) {
  completeHello();
  fskit::rpc::v1::ReadLinkRequest readLinkRequest;
  readLinkRequest.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::ReadLink,
          10,
          readLinkRequest.SerializeAsString()));
  // The getattr waits for the readlink.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  EXPECT_FALSE(dispatcher_->waitForPendingCalls(2, 250ms));
  EXPECT_FALSE(dispatcher_->getattrFetch().has_value());

  dispatcher_->completePendingCall(0);
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(2));
  const auto fetch = dispatcher_->getattrFetch();
  ASSERT_TRUE(fetch.has_value());
  EXPECT_EQ(ObjectFetchContext::Cause::Fs, fetch->cause);
  EXPECT_EQ(kDefaultFsImportPriority, fetch->priority);
  EXPECT_EQ("fskit_readlink", fetch->detail);
  dispatcher_->completePendingCall(1);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto readLinkFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, readLinkFrame.header.error);
  fskit::rpc::v1::ReadLinkResponse readLinkResponse;
  ASSERT_TRUE(readLinkResponse.ParseFromString(readLinkFrame.payload));
  EXPECT_EQ("target", readLinkResponse.target());
  EXPECT_TRUE(readLinkResponse.has_attributes());
}

TEST_F(FSKitRpcChannelTest, pendingRequestsHoldNoDispatchThread) {
  completeHello();
  // Twice as many as there are dispatch threads.
  constexpr uint64_t kRequests = 32;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kPendingInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  std::set<uint64_t> expectedReplies;
  for (uint64_t requestId = 1; requestId <= kRequests; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
    expectedReplies.insert(requestId);
  }
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(kRequests));

  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 100));
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto ping = readResponse(clientSocket_.fd());
  EXPECT_EQ(100, ping.header.requestId);
  EXPECT_EQ(0, ping.header.error);

  for (size_t call = kRequests; call > 0; --call) {
    dispatcher_->completePendingCall(call - 1);
  }
  std::set<uint64_t> replies;
  for (uint64_t reply = 0; reply < kRequests; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    const auto response = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, response.header.error);
    replies.insert(response.header.requestId);
  }
  EXPECT_EQ(expectedReplies, replies);
}

TEST_F(FSKitRpcChannelLimitTest, pendingRequestsCountAgainstTheLimit) {
  completeHello();
  constexpr uint64_t kLimit = 80;
  constexpr uint64_t kPingId = 100;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kPendingInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  std::set<uint64_t> expectedReplies;
  for (uint64_t requestId = 1; requestId <= kLimit; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
    expectedReplies.insert(requestId);
  }
  // Every request is pending, so every dispatch thread is idle.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(kLimit));

  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());
  const auto waitsBefore =
      counter(*dispatcher_, "fskit.rpc.inflight_limit_waits.sum");
  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, kPingId));
  // The Ping is the 81st request. The reader holds it while the pending
  // requests still count against the limit.
  ASSERT_NO_FATAL_FAILURE(waitForInFlightWaiter());
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 0ms));

  // The completed request stops counting after its reply.
  dispatcher_->completePendingCall(0);
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto first = readResponse(clientSocket_.fd());
  EXPECT_EQ(fskit::rpc::Opcode::GetAttributes, first.header.opcode);
  EXPECT_EQ(0, first.header.error);
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto ping = readResponse(clientSocket_.fd());
  EXPECT_EQ(kPingId, ping.header.requestId);
  EXPECT_EQ(
      1,
      counter(*dispatcher_, "fskit.rpc.inflight_limit_waits.sum") -
          waitsBefore);

  dispatcher_->completePendingCalls();
  std::set<uint64_t> replies{first.header.requestId};
  for (uint64_t reply = 1; reply < kLimit; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    const auto response = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, response.header.error);
    replies.insert(response.header.requestId);
  }
  EXPECT_EQ(expectedReplies, replies);
}

TEST_F(FSKitRpcChannelTest, fenceCompletesWhileManyRequestsArePending) {
  completeHello();
  // Under the fixture's limit, so the reader still reads the acknowledgement.
  constexpr uint64_t kRequests = 100;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kPendingInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= kRequests; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, getattrPayload));
  }
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(kRequests));

  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto completion = channel_->completeInvalidations();
  ASSERT_NO_FATAL_FAILURE(readInvalidations(1, 1));
  sendInvalidationAck(1);
  std::move(completion).get(10s);

  dispatcher_->completePendingCalls();
  for (uint64_t reply = 0; reply < kRequests; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  }
}

TEST_F(FSKitRpcChannelTest, continuationsRunOnDispatchThreads) {
  completeHello();
  fskit::rpc::v1::ReadLinkRequest readLinkRequest;
  readLinkRequest.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::ReadLink,
          10,
          readLinkRequest.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));

  // Completes the readlink the way a store thread completes a fetch.
  std::thread store{[this] {
    folly::setThreadName("store");
    dispatcher_->completePendingCall(0);
  }};
  store.join();
  // The getattr after the readlink is pending call 1.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(2));
  const auto threads = dispatcher_->getattrThreads();
  ASSERT_EQ(1u, threads.size());
  // folly keeps the first 15 characters of a thread name.
  EXPECT_TRUE(threads[0].starts_with("FSKitRpcDispatc")) << threads[0];
  dispatcher_->completePendingCall(1);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
}

TEST_F(FSKitRpcChannelTest, sessionEndWaitsForPendingRequests) {
  completeHello();
  // Holds every dispatch thread, so that the pending getattr waits in the
  // queue until the session has stopped.
  fskit::rpc::v1::GetAttributesRequest blocked;
  blocked.set_inode(kBlockedInode);
  const auto blockedPayload = blocked.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= 16; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, blockedPayload));
  }
  fskit::rpc::v1::GetAttributesRequest pending;
  pending.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 17, pending.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());

  std::move(channel_->unmount(UnmountOptions{})).get(10s);
  clientSocket_.close();
  ASSERT_NO_FATAL_FAILURE(waitForInFlightWaiter());
  dispatcher_->releaseBlockedGetattrs();
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  EXPECT_FALSE(stopFuture_->isReady());

  dispatcher_->completePendingCall(0);
  EXPECT_TRUE(waitForStop() != nullptr);
}

TEST_F(FSKitRpcChannelTest, sessionLossReturnsTheReferenceOfAPendingLookup) {
  completeHello();
  fskit::rpc::v1::LookupRequest lookupRequest;
  lookupRequest.set_parent_inode(1);
  lookupRequest.set_name("pending");
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Lookup, 11, lookupRequest.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));

  clientSocket_.close();
  /* sleep override */ std::this_thread::sleep_for(250ms);
  EXPECT_FALSE(stopFuture_->isReady());

  dispatcher_->completePendingCall(0);
  waitForStop();
  EXPECT_EQ(1, dispatcher_->reclaims(42));
}

TEST_F(FSKitRpcChannelTest, invalidInodeReturnsErrno) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest request;

  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, request.SerializeAsString()));

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(10, response.header.requestId);
  EXPECT_EQ(EINVAL, response.header.error);
}

TEST_F(FSKitRpcChannelTest, nonUtf8NameReturnsEILSEQ) {
  completeHello();
  fskit::rpc::v1::LookupRequest request;
  request.set_parent_inode(1);
  request.set_name("\xff");

  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Lookup, 10, request.SerializeAsString()));

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(10, response.header.requestId);
  EXPECT_EQ(EILSEQ, response.header.error);
}

TEST_F(FSKitRpcChannelTest, readdirStopsAtMaximumBytesAndResumesFromCookie) {
  completeHello();
  uint64_t requestId = 10;
  const auto readDirectory = [&](uint64_t cookie, uint32_t maximumBytes) {
    fskit::rpc::v1::ReadDirectoryRequest request;
    request.set_directory_inode(1);
    request.set_cookie(cookie);
    request.set_maximum_bytes(maximumBytes);
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::ReadDirectory,
            requestId++,
            request.SerializeAsString()));
    const auto frame = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, frame.header.error);
    fskit::rpc::v1::ReadDirectoryResponse response;
    EXPECT_TRUE(response.ParseFromString(frame.payload));
    return response;
  };

  const auto whole = readDirectory(0, 64 << 10);
  EXPECT_TRUE(whole.eof());
  ASSERT_EQ(2, whole.entries_size());

  // One byte short of the whole listing, so the second entry does not fit.
  const auto maximumBytes = static_cast<uint32_t>(whole.ByteSizeLong() - 1);
  const auto first = readDirectory(0, maximumBytes);
  EXPECT_LE(first.ByteSizeLong(), maximumBytes);
  EXPECT_FALSE(first.eof());
  ASSERT_EQ(1, first.entries_size());
  EXPECT_EQ(42, first.entries(0).inode());

  const auto rest = readDirectory(first.entries(0).cookie(), maximumBytes);
  EXPECT_TRUE(rest.eof());
  ASSERT_EQ(1, rest.entries_size());
  EXPECT_EQ(43, rest.entries(0).inode());
}

TEST_F(FSKitRpcChannelTest, readdirSendsThePageTheDispatcherReturns) {
  completeHello();
  constexpr uint32_t kMaximumBytes = 64 << 10;
  std::vector<std::string> expected;
  for (uint64_t i = 0; i < MetadataDispatcher::kLongNameCount; ++i) {
    expected.push_back(MetadataDispatcher::longName(i));
  }

  std::vector<std::string> names;
  uint64_t requestId = 10;
  uint64_t cookie = 0;
  bool eof = false;
  while (!eof) {
    fskit::rpc::v1::ReadDirectoryRequest request;
    request.set_directory_inode(MetadataDispatcher::kLongDirectory);
    request.set_cookie(cookie);
    request.set_requested_attributes(std::numeric_limits<uint64_t>::max());
    request.set_maximum_bytes(kMaximumBytes);
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::ReadDirectory,
            requestId++,
            request.SerializeAsString()));
    const auto frame = readResponse(clientSocket_.fd());
    ASSERT_EQ(0, frame.header.error);
    EXPECT_LE(frame.payload.size(), kMaximumBytes);
    fskit::rpc::v1::ReadDirectoryResponse response;
    ASSERT_TRUE(response.ParseFromString(frame.payload));
    ASSERT_FALSE(response.entries().empty());

    // The byte budget ended the page in the dispatcher, so the channel had
    // nothing to cut.
    EXPECT_EQ(
        dispatcher_->lastReaddirPageSize(),
        static_cast<size_t>(response.entries_size()));
    if (!response.eof()) {
      EXPECT_LT(response.entries_size(), 256);
    }
    for (const auto& entry : response.entries()) {
      EXPECT_TRUE(entry.has_attributes());
      names.push_back(entry.name());
    }
    // A listing that repeats entries must not loop forever.
    ASSERT_LE(names.size(), expected.size());
    cookie = response.entries().rbegin()->cookie();
    eof = response.eof();
  }

  EXPECT_EQ(expected, names);
}

fskit::rpc::v1::FileType fileTypeOfDtype(uint8_t type) {
  switch (type) {
    case DT_FIFO:
      return fskit::rpc::v1::FILE_TYPE_FIFO;
    case DT_CHR:
      return fskit::rpc::v1::FILE_TYPE_CHARACTER_DEVICE;
    case DT_DIR:
      return fskit::rpc::v1::FILE_TYPE_DIRECTORY;
    case DT_BLK:
      return fskit::rpc::v1::FILE_TYPE_BLOCK_DEVICE;
    case DT_REG:
      return fskit::rpc::v1::FILE_TYPE_REGULAR;
    case DT_LNK:
      return fskit::rpc::v1::FILE_TYPE_SYMLINK;
    case DT_SOCK:
      return fskit::rpc::v1::FILE_TYPE_SOCKET;
    default:
      return fskit::rpc::v1::FILE_TYPE_UNSPECIFIED;
  }
}

fskit::rpc::v1::FileType fileTypeOfMode(mode_t mode) {
  switch (mode & S_IFMT) {
    case S_IFIFO:
      return fskit::rpc::v1::FILE_TYPE_FIFO;
    case S_IFCHR:
      return fskit::rpc::v1::FILE_TYPE_CHARACTER_DEVICE;
    case S_IFDIR:
      return fskit::rpc::v1::FILE_TYPE_DIRECTORY;
    case S_IFBLK:
      return fskit::rpc::v1::FILE_TYPE_BLOCK_DEVICE;
    case S_IFLNK:
      return fskit::rpc::v1::FILE_TYPE_SYMLINK;
    case S_IFSOCK:
      return fskit::rpc::v1::FILE_TYPE_SOCKET;
    default:
      return fskit::rpc::v1::FILE_TYPE_REGULAR;
  }
}

void setTimestamp(const timespec& time, fskit::rpc::v1::Timestamp* message) {
  message->set_seconds(time.tv_sec);
  message->set_nanoseconds(static_cast<uint32_t>(time.tv_nsec));
}

fskit::rpc::v1::DirectoryEntry generatedEntry(
    const FSKitDispatcher::ReaddirEntry& entry) {
  fskit::rpc::v1::DirectoryEntry message;
  message.set_inode(entry.ino.get());
  message.set_name(entry.name);
  message.set_cookie(static_cast<uint64_t>(entry.cookie));
  message.set_type(fileTypeOfDtype(entry.type));
  if (entry.attributes) {
    const auto& stat = *entry.attributes;
    auto* attributes = message.mutable_attributes();
    attributes->set_inode(entry.ino.get());
    attributes->set_type(fileTypeOfMode(stat.st_mode));
    attributes->set_mode(stat.st_mode);
    attributes->set_link_count(stat.st_nlink);
    attributes->set_uid(stat.st_uid);
    attributes->set_gid(stat.st_gid);
    attributes->set_size(static_cast<uint64_t>(stat.st_size));
    attributes->set_allocated_bytes(
        static_cast<uint64_t>(stat.st_blocks) * 512);
    setTimestamp(stat.st_atimespec, attributes->mutable_access_time());
    setTimestamp(stat.st_mtimespec, attributes->mutable_modification_time());
    setTimestamp(stat.st_ctimespec, attributes->mutable_change_time());
  }
  return message;
}

struct ReaddirReply {
  uint32_t error;
  std::string payload;
};

/**
 * The reply that the channel owes for `page` when the payload may take
 * `maximumPayload` bytes, built with the generated classes. An entry is kept
 * while the reply fits, counted with the eof flag the page came with. A page
 * that loses an entry loses the flag, and a reply that can't hold the first
 * entry is EOVERFLOW.
 */
ReaddirReply generatedReply(
    const FSKitDispatcher::ReaddirRes& page,
    size_t maximumPayload) {
  fskit::rpc::v1::ReadDirectoryResponse response;
  response.set_verifier(page.verifier);
  response.set_eof(page.isEof);
  size_t size = response.ByteSizeLong();
  if (size > maximumPayload) {
    return {EOVERFLOW, {}};
  }
  for (const auto& entry : page.entries) {
    fskit::rpc::v1::ReadDirectoryResponse one;
    *one.add_entries() = generatedEntry(entry);
    const auto entrySize = one.ByteSizeLong();
    if (size + entrySize > maximumPayload) {
      if (response.entries().empty()) {
        return {EOVERFLOW, {}};
      }
      response.set_eof(false);
      break;
    }
    size += entrySize;
    response.add_entries()->Swap(one.mutable_entries(0));
  }
  return {0, response.SerializeAsString()};
}

::testing::AssertionResult samePayload(
    std::string_view generated,
    std::string_view sent) {
  if (generated == sent) {
    return ::testing::AssertionSuccess();
  }
  const auto offset = static_cast<size_t>(
      std::mismatch(
          generated.begin(), generated.end(), sent.begin(), sent.end())
          .first -
      generated.begin());
  const auto hex = [offset](std::string_view bytes) {
    std::string digits;
    for (const auto byte : bytes.substr(offset, 16)) {
      constexpr char kDigits[] = "0123456789abcdef";
      digits.push_back(kDigits[static_cast<uint8_t>(byte) >> 4]);
      digits.push_back(kDigits[static_cast<uint8_t>(byte) & 15]);
    }
    return digits;
  };
  return ::testing::AssertionFailure()
      << "the generated code writes " << generated.size()
      << " bytes and the channel sent " << sent.size()
      << ". They differ from byte " << offset << " on: " << hex(generated)
      << " against " << hex(sent);
}

fskit::rpc::v1::ReadDirectoryRequest readDirectoryRequest(
    uint64_t directory,
    uint64_t cookie,
    bool attributes,
    uint32_t maximumBytes) {
  fskit::rpc::v1::ReadDirectoryRequest request;
  request.set_directory_inode(directory);
  request.set_cookie(cookie);
  request.set_requested_attributes(attributes ? 1 : 0);
  request.set_maximum_bytes(maximumBytes);
  return request;
}

/**
 * Sends `request` and expects the reply to be, byte for byte, what the
 * generated classes serialize for the page that `dispatcher` returned.
 */
Response expectGeneratedReply(
    int fd,
    MetadataDispatcher& dispatcher,
    const fskit::rpc::v1::ReadDirectoryRequest& request) {
  writeAll(
      fd,
      makeFrame(
          fskit::rpc::Opcode::ReadDirectory, 10, request.SerializeAsString()));
  auto frame = readResponse(fd);
  const auto generated = generatedReply(
      dispatcher.lastReaddirPage(),
      std::min<size_t>(
          request.maximum_bytes(),
          fskit::rpc::kMaximumFrameBytes - fskit::rpc::kFrameHeaderSize));
  EXPECT_EQ(generated.error, frame.header.error);
  EXPECT_TRUE(samePayload(generated.payload, frame.payload));

  fskit::rpc::v1::ReadDirectoryResponse parsed;
  EXPECT_TRUE(parsed.ParseFromString(frame.payload));
  EXPECT_TRUE(samePayload(parsed.SerializeAsString(), frame.payload));
  return frame;
}

TEST_F(FSKitRpcChannelTest, readdirReplyIsTheGeneratedEncoding) {
  completeHello();
  for (const uint64_t directory :
       {uint64_t{1}, uint64_t{MetadataDispatcher::kLongDirectory}}) {
    for (const bool attributes : {false, true}) {
      SCOPED_TRACE(
          "directory " + std::to_string(directory) +
          (attributes ? " with attributes" : " without attributes"));
      uint64_t cookie = 0;
      bool eof = false;
      while (!eof) {
        const auto frame = expectGeneratedReply(
            clientSocket_.fd(),
            *dispatcher_,
            readDirectoryRequest(directory, cookie, attributes, 64 << 10));
        ASSERT_EQ(0, frame.header.error);
        fskit::rpc::v1::ReadDirectoryResponse response;
        ASSERT_TRUE(response.ParseFromString(frame.payload));
        ASSERT_FALSE(response.entries().empty());
        // A listing that repeats a cookie must not loop forever.
        ASSERT_NE(cookie, response.entries().rbegin()->cookie());
        cookie = response.entries().rbegin()->cookie();
        eof = response.eof();
      }
    }
  }
}

struct stat makeStat(
    mode_t mode,
    off_t size,
    timespec accessTime,
    timespec modificationTime,
    timespec changeTime) {
  struct stat attributes{};
  attributes.st_mode = mode;
  attributes.st_nlink = 1;
  attributes.st_uid = 501;
  attributes.st_gid = 20;
  attributes.st_size = size;
  attributes.st_blocks = (size + 511) / 512;
  attributes.st_atimespec = accessTime;
  attributes.st_mtimespec = modificationTime;
  attributes.st_ctimespec = changeTime;
  return attributes;
}

// The largest value of every field. The negative ones are the largest once
// they are cast to the unsigned type of their field.
struct stat largestStat() {
  struct stat attributes{};
  attributes.st_mode = std::numeric_limits<mode_t>::max();
  attributes.st_nlink = std::numeric_limits<nlink_t>::max();
  attributes.st_uid = std::numeric_limits<uid_t>::max();
  attributes.st_gid = std::numeric_limits<gid_t>::max();
  attributes.st_size = -1;
  attributes.st_blocks = -1;
  attributes.st_atimespec = timespec{-1, -1};
  attributes.st_mtimespec =
      timespec{std::numeric_limits<time_t>::min(), 999'999'999};
  attributes.st_ctimespec =
      timespec{std::numeric_limits<time_t>::max(), 999'999'999};
  return attributes;
}

TEST_F(FSKitRpcChannelTest, readdirWritesEveryFieldAsTheGeneratedCodeDoes) {
  completeHello();
  using Entry = FSKitDispatcher::ReaddirEntry;
  using Page = FSKitDispatcher::ReaddirRes;
  constexpr timespec kEpoch{0, 0};
  constexpr timespec kNow{1'795'218'000, 123'456'789};
  const auto file = makeStat(S_IFREG | 0644, 4096, kNow, kNow, kNow);
  const struct stat zero{};
  const auto largestInode = InodeNumber{std::numeric_limits<uint64_t>::max()};
  const auto largestCookie = std::numeric_limits<FileOffset>::max();

  std::vector<std::pair<std::string, Page>> pages;
  for (const uint64_t verifier :
       {uint64_t{0}, uint64_t{1}, std::numeric_limits<uint64_t>::max()}) {
    for (const bool eof : {false, true}) {
      const auto trailer = "verifier " + std::to_string(verifier) +
          (eof ? ", eof" : ", not eof");
      pages.emplace_back("an empty page, " + trailer, Page{{}, verifier, eof});
      pages.emplace_back(
          "one entry, " + trailer,
          Page{
              {Entry{InodeNumber{42}, "child", DT_REG, 44, file}},
              verifier,
              eof});
    }
  }

  pages.emplace_back(
      "zero values",
      Page{
          {
              Entry{InodeNumber{1}, "", DT_UNKNOWN, 0, std::nullopt},
              Entry{InodeNumber{1}, "", DT_UNKNOWN, 0, zero},
          },
          1,
          true});
  pages.emplace_back(
      "the largest values",
      Page{
          {
              Entry{
                  largestInode,
                  std::string(255, 'n'),
                  DT_SOCK,
                  largestCookie,
                  largestStat()},
              // A cookie is never negative. As a varint this one is the
              // longest.
              Entry{largestInode, "n", DT_WHT, -1, largestStat()},
              Entry{
                  largestInode,
                  std::string(20000, 'n'),
                  DT_SOCK,
                  largestCookie,
                  std::nullopt},
          },
          std::numeric_limits<uint64_t>::max(),
          true});
  pages.emplace_back(
      "times before 1970 and timestamps that lack a field",
      Page{
          {
              Entry{
                  InodeNumber{5},
                  "before",
                  DT_REG,
                  7,
                  makeStat(
                      S_IFREG | 0444,
                      1,
                      timespec{-1, 0},
                      timespec{-1, 999'999'999},
                      timespec{-86400 * 365, 5})},
              Entry{
                  InodeNumber{6},
                  "partial",
                  DT_REG,
                  8,
                  makeStat(
                      S_IFREG | 0444,
                      0,
                      kEpoch,
                      timespec{0, 5},
                      timespec{7, 0})},
          },
          1,
          false});

  Page types{{}, 1, true};
  const std::vector<std::pair<uint8_t, mode_t>> kinds{
      {DT_UNKNOWN, 0},
      {DT_FIFO, S_IFIFO | 0600},
      {DT_CHR, S_IFCHR | 0600},
      {DT_DIR, S_IFDIR | 0755},
      {DT_BLK, S_IFBLK | 0600},
      {DT_REG, S_IFREG | 0644},
      {DT_LNK, S_IFLNK | 0777},
      {DT_SOCK, S_IFSOCK | 0600},
      {DT_WHT, S_IFWHT},
  };
  for (const auto& [type, mode] : kinds) {
    const auto ino = 100 + types.entries.size();
    types.entries.push_back(
        Entry{
            InodeNumber{ino},
            "type" + std::to_string(type),
            type,
            static_cast<FileOffset>(ino + 2),
            makeStat(mode, 12, kNow, kEpoch, kNow)});
  }
  pages.emplace_back("every file type", std::move(types));

  // An entry with an even name length has no attributes, as when its stat
  // failed. The length of an entry takes two bytes from 128 bytes on.
  Page names{{}, 1, false};
  for (size_t length = 0; length <= 255; ++length) {
    const auto ino = 1000 + length;
    names.entries.push_back(
        Entry{
            InodeNumber{ino},
            std::string(length, 'a'),
            DT_REG,
            static_cast<FileOffset>(ino + 2),
            length % 2 == 0 ? std::nullopt : std::optional<struct stat>{file}});
  }
  pages.emplace_back("names of every length", std::move(names));

  for (const auto& [what, page] : pages) {
    SCOPED_TRACE(what);
    dispatcher_->setScriptedPage(page);
    const auto frame = expectGeneratedReply(
        clientSocket_.fd(),
        *dispatcher_,
        readDirectoryRequest(
            MetadataDispatcher::kScriptedDirectory, 0, true, 1 << 20));
    EXPECT_EQ(0, frame.header.error);
  }
}

// A page that is larger than its budget allows, which FSKitDispatcherImpl
// never returns: an entry with short values, one with a two-byte length, one
// without attributes, one with the longest name, and a last short one.
FSKitDispatcher::ReaddirRes pageOverItsBudget(uint64_t verifier, bool eof) {
  using Entry = FSKitDispatcher::ReaddirEntry;
  constexpr timespec kNow{1'795'218'000, 123'456'789};
  const auto file = makeStat(S_IFREG | 0644, 4096, kNow, kNow, kNow);
  return {
      {
          Entry{InodeNumber{5}, "a", DT_REG, 7, file},
          Entry{InodeNumber{300}, std::string(130, 'b'), DT_DIR, 302, file},
          Entry{
              InodeNumber{70000}, "no-attributes", DT_LNK, 70002, std::nullopt},
          Entry{
              InodeNumber{uint64_t{1} << 40},
              std::string(255, 'c'),
              DT_REG,
              (int64_t{1} << 40) + 2,
              largestStat()},
          Entry{InodeNumber{9}, "z", DT_REG, 11, std::nullopt},
      },
      verifier,
      eof,
  };
}

TEST_F(FSKitRpcChannelTest, readdirCutsAPageThatIsOverItsLimit) {
  completeHello();
  for (const bool eof : {true, false}) {
    SCOPED_TRACE(eof ? "eof" : "not eof");
    // Without the eof flag and with the verifier 0 nothing follows the
    // entries in the reply.
    const auto page = pageOverItsBudget(eof ? 1 : 0, eof);
    dispatcher_->setScriptedPage(page);
    const auto wholeSize =
        generatedReply(page, std::numeric_limits<size_t>::max()).payload.size();

    // How many replies had the index's number of entries.
    std::vector<size_t> replies(page.entries.size() + 1, 0);
    size_t errors = 0;
    for (uint32_t maximumBytes = 1; maximumBytes <= wholeSize + 2;
         ++maximumBytes) {
      if (HasFailure()) {
        // One wrong reply is enough to read.
        return;
      }
      SCOPED_TRACE("maximum_bytes " + std::to_string(maximumBytes));
      const auto frame = expectGeneratedReply(
          clientSocket_.fd(),
          *dispatcher_,
          readDirectoryRequest(
              MetadataDispatcher::kScriptedDirectory, 0, true, maximumBytes));
      EXPECT_LE(frame.payload.size(), maximumBytes);
      if (frame.header.error != 0) {
        EXPECT_EQ(EOVERFLOW, frame.header.error);
        ++errors;
        continue;
      }
      fskit::rpc::v1::ReadDirectoryResponse response;
      ASSERT_TRUE(response.ParseFromString(frame.payload));
      const auto entries = static_cast<size_t>(response.entries_size());
      ASSERT_LT(entries, replies.size());
      ++replies[entries];
      // The whole page is sent as soon as its real size fits, which is long
      // before the upper bounds of its entries do.
      EXPECT_EQ(maximumBytes >= wholeSize, entries == page.entries.size());
      EXPECT_EQ(eof && entries == page.entries.size(), response.eof());
    }

    EXPECT_GT(errors, 0u);
    EXPECT_EQ(0u, replies[0]);
    for (size_t entries = 1; entries < replies.size(); ++entries) {
      EXPECT_GT(replies[entries], 0u) << entries << " entries";
    }
    EXPECT_EQ(3u, replies[page.entries.size()]);
  }
}

TEST_F(FSKitRpcChannelTest, readdirFailsWhenTheLimitIsBelowVerifierAndEof) {
  completeHello();
  // No entries, so the reply is the longest verifier and the eof flag.
  const FSKitDispatcher::ReaddirRes page{
      {}, std::numeric_limits<uint64_t>::max(), true};
  dispatcher_->setScriptedPage(page);
  const auto wholeSize =
      generatedReply(page, std::numeric_limits<size_t>::max()).payload.size();

  for (uint32_t maximumBytes = 1; maximumBytes <= wholeSize + 2;
       ++maximumBytes) {
    if (HasFailure()) {
      return;
    }
    SCOPED_TRACE("maximum_bytes " + std::to_string(maximumBytes));
    const auto frame = expectGeneratedReply(
        clientSocket_.fd(),
        *dispatcher_,
        readDirectoryRequest(
            MetadataDispatcher::kScriptedDirectory, 0, true, maximumBytes));
    EXPECT_EQ(maximumBytes < wholeSize ? EOVERFLOW : 0, frame.header.error);
  }
}

TEST_F(FSKitRpcChannelTest, readdirCutsAPageAtTheFrameLimit) {
  completeHello();
  constexpr size_t kMaximumPayload =
      fskit::rpc::kMaximumFrameBytes - fskit::rpc::kFrameHeaderSize;
  const auto sizeAtTheLimit = [](const FSKitDispatcher::ReaddirRes& page) {
    return generatedReply(page, kMaximumPayload).payload.size();
  };
  // Not eof, so that the reply needs no room for a flag it doesn't send.
  FSKitDispatcher::ReaddirRes page{{}, 1, false};
  for (uint64_t ino = 1000; ino < 13000; ++ino) {
    page.entries.push_back(
        FSKitDispatcher::ReaddirEntry{
            InodeNumber{ino},
            MetadataDispatcher::longName(ino),
            DT_REG,
            static_cast<FileOffset>(ino + 2),
            largestStat()});
  }
  // The first name is made longer by the bytes that the reply leaves free, so
  // that an entry ends exactly at the limit. Then it is made one byte longer.
  const auto cutSize = sizeAtTheLimit(page);
  ASSERT_LT(kMaximumPayload - cutSize, 512u);
  page.entries[0].name.append(kMaximumPayload - cutSize, 'x');
  ASSERT_EQ(kMaximumPayload, sizeAtTheLimit(page));

  for (const bool oneByteOver : {false, true}) {
    SCOPED_TRACE(oneByteOver ? "one byte over the limit" : "at the limit");
    if (oneByteOver) {
      page.entries[0].name.push_back('x');
    }
    dispatcher_->setScriptedPage(page);
    const auto frame = expectGeneratedReply(
        clientSocket_.fd(),
        *dispatcher_,
        readDirectoryRequest(
            MetadataDispatcher::kScriptedDirectory,
            0,
            true,
            std::numeric_limits<uint32_t>::max()));
    EXPECT_EQ(0, frame.header.error);
    if (oneByteOver) {
      EXPECT_LT(frame.payload.size(), kMaximumPayload);
    } else {
      EXPECT_EQ(kMaximumPayload, frame.payload.size());
    }
  }
}

// One line for each field of `message`, as FSKitRpc.proto declares it.
std::vector<std::string> declaredFields(
    const google::protobuf::Descriptor* message) {
  std::vector<std::string> fields;
  for (int index = 0; index < message->field_count(); ++index) {
    const auto* field = message->field(index);
    std::string declaration;
    if (field->is_repeated()) {
      declaration += "repeated ";
    } else if (field->has_presence() && field->message_type() == nullptr) {
      declaration += "optional ";
    }
    if (field->message_type() != nullptr) {
      declaration += std::string{field->message_type()->name()};
    } else if (field->enum_type() != nullptr) {
      declaration += std::string{field->enum_type()->name()};
    } else {
      declaration += std::string{field->type_name()};
    }
    declaration += " " + std::string{field->name()} + " = " +
        std::to_string(field->number());
    fields.push_back(std::move(declaration));
  }
  return fields;
}

TEST(FSKitRpcReaddirEncoderTest, messagesHaveTheFieldsTheEncoderWrites) {
  using Fields = std::vector<std::string>;
  const auto expectFields = [](const google::protobuf::Descriptor* message,
                               const Fields& fields) {
    EXPECT_EQ(fields, declaredFields(message))
        << "FSKitRpc.proto changed " << message->name()
        << ". FSKitRpcChannel.cpp writes this message by hand in a"
        << " ReadDirectory reply and does not use the generated serializer."
        << " Update writeTimestamp(), writeAttributes(), writeEntry() or"
        << " handleReadDirectory() there, the kMaximum...Bytes bounds and the"
        << " k...Room constants, then generatedEntry() and this test's list.";
  };
  expectFields(
      fskit::rpc::v1::Timestamp::descriptor(),
      Fields{"int64 seconds = 1", "uint32 nanoseconds = 2"});
  expectFields(
      fskit::rpc::v1::Attributes::descriptor(),
      Fields{
          "uint64 inode = 1",
          "FileType type = 2",
          "uint32 mode = 3",
          "uint32 link_count = 4",
          "uint32 uid = 5",
          "uint32 gid = 6",
          "uint64 size = 7",
          "uint64 allocated_bytes = 8",
          "Timestamp access_time = 9",
          "Timestamp modification_time = 10",
          "Timestamp change_time = 11",
      });
  expectFields(
      fskit::rpc::v1::DirectoryEntry::descriptor(),
      Fields{
          "uint64 inode = 1",
          "bytes name = 2",
          "uint64 cookie = 3",
          "FileType type = 4",
          "Attributes attributes = 5",
      });
  expectFields(
      fskit::rpc::v1::ReadDirectoryResponse::descriptor(),
      Fields{
          "repeated DirectoryEntry entries = 1",
          "uint64 verifier = 2",
          "bool eof = 3",
      });
}

TEST_F(FSKitRpcChannelTest, readdirReturnsAttributesVerifierAndExactEof) {
  completeHello();
  fskit::rpc::v1::ReadDirectoryRequest request;
  request.set_directory_inode(1);
  request.set_requested_attributes(std::numeric_limits<uint64_t>::max());
  request.set_maximum_bytes(64 << 10);

  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::ReadDirectory, 10, request.SerializeAsString()));

  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::ReadDirectoryResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(1, response.verifier());
  EXPECT_TRUE(response.eof());
  ASSERT_EQ(2, response.entries_size());
  EXPECT_EQ(42, response.entries(0).inode());
  EXPECT_EQ(44, response.entries(0).cookie());
  EXPECT_TRUE(response.entries(0).has_attributes());
  EXPECT_EQ(12, response.entries(0).attributes().size());
}

TEST_F(FSKitRpcChannelTest, fileDataOperationsReturnPostAttributes) {
  completeHello();

  fskit::rpc::v1::ReadLinkRequest readLinkRequest;
  readLinkRequest.set_inode(42);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::ReadLink,
          10,
          readLinkRequest.SerializeAsString()));
  auto readLinkFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, readLinkFrame.header.error);
  fskit::rpc::v1::ReadLinkResponse readLinkResponse;
  ASSERT_TRUE(readLinkResponse.ParseFromString(readLinkFrame.payload));
  EXPECT_EQ("target", readLinkResponse.target());
  EXPECT_TRUE(readLinkResponse.has_attributes());

  fskit::rpc::v1::WriteRequest writeRequest;
  writeRequest.set_inode(42);
  writeRequest.set_requested_attributes(std::numeric_limits<uint64_t>::max());
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Write,
          11,
          writeRequest.SerializeAsString(),
          "bye"));
  auto writeFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, writeFrame.header.error);
  fskit::rpc::v1::WriteResponse writeResponse;
  ASSERT_TRUE(writeResponse.ParseFromString(writeFrame.payload));
  EXPECT_EQ(3, writeResponse.written());
  EXPECT_TRUE(writeResponse.has_attributes());

  fskit::rpc::v1::ReadRequest readRequest;
  readRequest.set_inode(42);
  readRequest.set_size(5);
  readRequest.set_requested_attributes(std::numeric_limits<uint64_t>::max());
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Read, 12, readRequest.SerializeAsString()));
  auto readFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, readFrame.header.error);
  fskit::rpc::v1::ReadResponse readResponseMessage;
  ASSERT_TRUE(readResponseMessage.ParseFromString(readFrame.payload));
  EXPECT_EQ("byelo", readFrame.raw);
  EXPECT_TRUE(readResponseMessage.has_attributes());

  // Interior chunks request no attributes; the daemon must skip the getattr.
  fskit::rpc::v1::ReadRequest attrlessRead;
  attrlessRead.set_inode(42);
  attrlessRead.set_size(5);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Read, 13, attrlessRead.SerializeAsString()));
  auto attrlessFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, attrlessFrame.header.error);
  fskit::rpc::v1::ReadResponse attrlessResponse;
  ASSERT_TRUE(attrlessResponse.ParseFromString(attrlessFrame.payload));
  EXPECT_EQ("byelo", attrlessFrame.raw);
  EXPECT_FALSE(attrlessResponse.has_attributes());

  fskit::rpc::v1::FsyncRequest fsyncRequest;
  fsyncRequest.set_inode(42);
  fsyncRequest.set_data_only(true);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::Fsync, 14, fsyncRequest.SerializeAsString()));
  auto fsyncFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, fsyncFrame.header.error);
  fskit::rpc::v1::FsyncResponse fsyncResponse;
  ASSERT_TRUE(fsyncResponse.ParseFromString(fsyncFrame.payload));
}

TEST_F(FSKitRpcChannelTest, largeWriteSentInPiecesReachesTheDispatcherIntact) {
  completeHello();
  std::string raw(200'000, '\0');
  for (size_t index = 0; index < raw.size(); ++index) {
    raw[index] = static_cast<char>(index % 251);
  }
  fskit::rpc::v1::WriteRequest request;
  request.set_inode(42);
  const auto frame = makeFrame(
      fskit::rpc::Opcode::Write, 10, request.SerializeAsString(), raw);
  const std::span<const uint8_t> bytes{frame};

  // The first piece ends inside the raw bytes. The rest are smaller and larger
  // than the channel's 16 KiB read buffer.
  size_t sent = 0;
  for (const auto piece :
       std::array<size_t, 6>{100, 5000, 16384, 1, 70000, 100000}) {
    writeAll(clientSocket_.fd(), bytes.subspan(sent, piece));
    sent += piece;
    // Lets the channel take this piece before the next one arrives.
    EXPECT_FALSE(isReadable(clientSocket_.fd(), 20ms));
  }
  writeAll(clientSocket_.fd(), bytes.subspan(sent));

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto reply = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, reply.header.error);
  fskit::rpc::v1::WriteResponse response;
  ASSERT_TRUE(response.ParseFromString(reply.payload));
  EXPECT_EQ(raw.size(), response.written());
  EXPECT_TRUE(raw == dispatcher_->contents());
}

TEST_F(FSKitRpcChannelTest, rawBytesOnNonWriteRequestDisconnect) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest request;
  request.set_inode(1);

  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes,
          10,
          request.SerializeAsString(),
          "raw"));

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  std::array<uint8_t, 1> byte;
  EXPECT_EQ(0, ::read(clientSocket_.fd(), byte.data(), byte.size()));
  auto stopData = std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
  EXPECT_TRUE(stopData->isUnmounted());
}

TEST_F(FSKitRpcChannelTest, createOperationsReturnChildAndParentAttributes) {
  completeHello();
  auto expectCreate = [this](
                          fskit::rpc::Opcode opcode,
                          uint64_t requestId,
                          std::string payload,
                          fskit::rpc::v1::FileType expectedType) {
    writeAll(
        clientSocket_.fd(), makeFrame(opcode, requestId, std::move(payload)));
    const auto frame = readResponse(clientSocket_.fd());
    ASSERT_EQ(0, frame.header.error);
    fskit::rpc::v1::CreateResponse response;
    ASSERT_TRUE(response.ParseFromString(frame.payload));
    EXPECT_EQ(expectedType, response.child_attributes().type());
    EXPECT_EQ(1, response.parent_attributes().inode());
    EXPECT_EQ(1, response.child_reference_count());
  };

  fskit::rpc::v1::CreateRequest create;
  create.set_parent_inode(1);
  create.set_name("file");
  create.set_mode(0644);
  expectCreate(
      fskit::rpc::Opcode::Create,
      10,
      create.SerializeAsString(),
      fskit::rpc::v1::FILE_TYPE_REGULAR);

  fskit::rpc::v1::CreateRequest mkdir;
  mkdir.set_parent_inode(1);
  mkdir.set_name("dir");
  mkdir.set_mode(0755);
  expectCreate(
      fskit::rpc::Opcode::Mkdir,
      11,
      mkdir.SerializeAsString(),
      fskit::rpc::v1::FILE_TYPE_DIRECTORY);

  fskit::rpc::v1::SymlinkRequest symlink;
  symlink.set_parent_inode(1);
  symlink.set_name("link");
  symlink.set_target("target");
  expectCreate(
      fskit::rpc::Opcode::Symlink,
      12,
      symlink.SerializeAsString(),
      fskit::rpc::v1::FILE_TYPE_SYMLINK);

  fskit::rpc::v1::CreateRequest socket;
  socket.set_parent_inode(1);
  socket.set_name("socket");
  socket.set_mode(0600);
  expectCreate(
      fskit::rpc::Opcode::MakeSocket,
      13,
      socket.SerializeAsString(),
      fskit::rpc::v1::FILE_TYPE_SOCKET);

  fskit::rpc::v1::ReclaimRequest reclaim;
  auto* reference = reclaim.add_references();
  reference->set_inode(42);
  reference->set_count(4);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Reclaim, 0, reclaim.SerializeAsString()));
  EXPECT_TRUE(dispatcher_->waitForReclaim(42, 4));
}

TEST_F(FSKitRpcChannelTest, destructiveOperationsReturnCompoundAttributes) {
  completeHello();

  fskit::rpc::v1::RemoveRequest remove;
  remove.set_parent_inode(1);
  remove.set_name("child");
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Remove, 10, remove.SerializeAsString()));
  auto removeFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, removeFrame.header.error);
  fskit::rpc::v1::RemoveResponse removeResponse;
  ASSERT_TRUE(removeResponse.ParseFromString(removeFrame.payload));
  EXPECT_EQ(42, removeResponse.removed_attributes().inode());
  EXPECT_EQ(1, removeResponse.parent_attributes().inode());

  fskit::rpc::v1::RenameRequest rename;
  rename.set_source_parent_inode(1);
  rename.set_source_name("child");
  rename.set_destination_parent_inode(1);
  rename.set_destination_name("overwritten");
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 11, rename.SerializeAsString()));
  auto renameFrame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, renameFrame.header.error);
  fskit::rpc::v1::RenameResponse renameResponse;
  ASSERT_TRUE(renameResponse.ParseFromString(renameFrame.payload));
  EXPECT_EQ(42, renameResponse.moved_attributes().inode());
  EXPECT_EQ(S_IFREG | 0644, renameResponse.moved_attributes().mode());
  EXPECT_EQ(1, renameResponse.source_parent_attributes().inode());
  EXPECT_EQ(1, renameResponse.destination_parent_attributes().inode());
  EXPECT_EQ(84, renameResponse.overwritten_attributes().inode());
  EXPECT_EQ(1, dispatcher_->renames());
}

TEST_F(FSKitRpcChannelTest, rmdirCallsTheDispatchersRmdir) {
  completeHello();
  fskit::rpc::v1::RemoveRequest remove;
  remove.set_parent_inode(1);
  remove.set_name("child");

  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rmdir, 10, remove.SerializeAsString()));

  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::RemoveResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(1, response.parent_attributes().inode());
  EXPECT_EQ(1, dispatcher_->rmdirs());
}

TEST_F(FSKitRpcChannelTest, renameRepliesWithTheDispatchersError) {
  completeHello();
  fskit::rpc::v1::RenameRequest rename;
  rename.set_source_parent_inode(1);
  // The test dispatcher has every name but this one.
  rename.set_source_name("missing");
  rename.set_destination_parent_inode(1);
  rename.set_destination_name("renamed");

  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 10, rename.SerializeAsString()));

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(ENOENT, response.header.error);
}

TEST_F(FSKitRpcChannelTest, renameRepliesWithTheDispatchersAttributes) {
  completeHello();
  fskit::rpc::v1::RenameRequest rename;
  rename.set_source_parent_inode(1);
  rename.set_source_name("child");
  rename.set_destination_parent_inode(1);
  rename.set_destination_name("renamed");

  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 10, rename.SerializeAsString()));

  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::RenameResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(42, response.moved_attributes().inode());
  EXPECT_EQ(S_IFREG | 0644, response.moved_attributes().mode());
  // The test dispatcher's root has two links, and its rename() returns the
  // destination directory with one more.
  EXPECT_EQ(2, response.source_parent_attributes().link_count());
  EXPECT_EQ(3, response.destination_parent_attributes().link_count());
  EXPECT_FALSE(response.has_overwritten_attributes());
}

TEST_F(FSKitRpcChannelTest, removeOfAMissingNameFails) {
  completeHello();
  fskit::rpc::v1::RemoveRequest remove;
  remove.set_parent_inode(1);
  remove.set_name("missing");

  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Remove, 10, remove.SerializeAsString()));

  const auto response = readResponse(clientSocket_.fd());
  EXPECT_EQ(ENOENT, response.header.error);
}

TEST_F(FSKitRpcChannelTest, pendingCreateRepliesWithTheDispatchersAttributes) {
  completeHello();
  dispatcher_->pendInode(1);
  fskit::rpc::v1::CreateRequest create;
  create.set_parent_inode(1);
  create.set_name("file");
  create.set_mode(0644);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Create, 10, create.SerializeAsString()));

  // The create is one call, which creates before its result pends.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  EXPECT_EQ(1, dispatcher_->creates());
  dispatcher_->completePendingCall(0);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::CreateResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(42, response.child_attributes().inode());
  EXPECT_EQ(1, response.parent_attributes().inode());
  EXPECT_EQ(1, response.child_reference_count());
  EXPECT_EQ(0, dispatcher_->reclaims(42));
}

TEST_F(FSKitRpcChannelTest, undeliveredCreateReplyReturnsItsReference) {
  completeHello();
  dispatcher_->pendInode(1);
  fskit::rpc::v1::CreateRequest create;
  create.set_parent_inode(1);
  create.set_name("file");
  create.set_mode(0644);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Create, 10, create.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));

  clientSocket_.close();
  dispatcher_->completePendingCall(0);
  waitForStop();

  const std::vector<std::pair<uint64_t, uint64_t>> expected{{42, 1}};
  EXPECT_EQ(expected, dispatcher_->reclaims());
}

TEST_F(FSKitRpcChannelTest, pendingRemoveRepliesWithTheDispatchersAttributes) {
  completeHello();
  dispatcher_->pendInode(42);
  fskit::rpc::v1::RemoveRequest remove;
  remove.set_parent_inode(1);
  remove.set_name("child");
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Remove, 10, remove.SerializeAsString()));

  // The remove is one call, which unlinks before its result pends.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  EXPECT_EQ(1, dispatcher_->unlinks());
  dispatcher_->completePendingCall(0);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::RemoveResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(42, response.removed_attributes().inode());
  EXPECT_EQ(1, response.parent_attributes().inode());
}

TEST_F(FSKitRpcChannelTest, pendingRenameRepliesWithTheDispatchersAttributes) {
  completeHello();
  dispatcher_->pendInode(42);
  fskit::rpc::v1::RenameRequest rename;
  rename.set_source_parent_inode(1);
  rename.set_source_name("child");
  rename.set_destination_parent_inode(1);
  rename.set_destination_name("renamed");
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 10, rename.SerializeAsString()));

  // The rename is one call, which renames before its result pends.
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  EXPECT_EQ(1, dispatcher_->renames());
  dispatcher_->completePendingCall(0);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  const auto frame = readResponse(clientSocket_.fd());
  ASSERT_EQ(0, frame.header.error);
  fskit::rpc::v1::RenameResponse response;
  ASSERT_TRUE(response.ParseFromString(frame.payload));
  EXPECT_EQ(42, response.moved_attributes().inode());
  EXPECT_EQ(2, response.source_parent_attributes().link_count());
  EXPECT_EQ(3, response.destination_parent_attributes().link_count());
  EXPECT_FALSE(response.has_overwritten_attributes());
}

TEST_F(FSKitRpcChannelTest, invalidationsFailWhenPeerDisconnects) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto completion = channel_->completeInvalidations();
  EXPECT_FALSE(completion.isReady());
  const auto notification = readResponse(clientSocket_.fd());
  ASSERT_EQ(fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);

  clientSocket_.close();

  EXPECT_THROW(std::move(completion).get(10s), std::system_error);
}

TEST_F(
    FSKitRpcChannelTest,
    invalidationsFailOnDisconnectWhileARequestIsInService) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kBlockedInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 2, getattr.SerializeAsString()));
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto completion = channel_->completeInvalidations();
  EXPECT_EQ(
      fskit::rpc::Opcode::InvalidationBatch,
      readResponse(clientSocket_.fd()).header.opcode);

  clientSocket_.close();

  // The getattr holds its dispatch thread until the release below, so the
  // session can't finish before these fences fail.
  EXPECT_EQ(EIO, systemErrorCode(folly::makeTryWith([&] {
              return std::move(completion).get(10s);
            })));
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  EXPECT_EQ(
      EIO, systemErrorCode(channel_->completeInvalidations().getTry(10s)));
  dispatcher_->releaseBlockedGetattrs();
}

TEST_F(
    FSKitRpcChannelTest,
    invalidationsFailOnDisconnectWhileARequestIsPending) {
  completeHello();
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 2, getattr.SerializeAsString()));
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto completion = channel_->completeInvalidations();
  EXPECT_EQ(
      fskit::rpc::Opcode::InvalidationBatch,
      readResponse(clientSocket_.fd()).header.opcode);

  clientSocket_.close();

  // The getattr is pending until it is completed below, so the session can't
  // finish before these fences fail.
  EXPECT_EQ(EIO, systemErrorCode(folly::makeTryWith([&] {
              return std::move(completion).get(10s);
            })));
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  EXPECT_EQ(
      EIO, systemErrorCode(channel_->completeInvalidations().getTry(10s)));
  EXPECT_FALSE(stopFuture_->isReady());
  dispatcher_->completePendingCall(0);
  waitForStop();
}

TEST_F(FSKitRpcChannelTest, invalidationsCompleteAfterAcknowledgement) {
  completeHello();
  FsChannel& fsChannel = *channel_;
  auto* invalidationChannel = fsChannel.getInvalidationChannel();
  ASSERT_NE(nullptr, invalidationChannel);
  invalidationChannel->invalidateInode(InodeNumber{42}, -1, 0);
  invalidationChannel->invalidateEntry(
      InodeNumber{1}, PathComponentPiece{"child"});

  auto completion = channel_->completeInvalidations();
  EXPECT_FALSE(completion.isReady());
  // The flush thread may send the first invalidation before the second is
  // queued, so they can arrive in one batch or two.
  std::vector<fskit::rpc::v1::Invalidation> received;
  while (received.size() < 2) {
    const auto notification = readResponse(clientSocket_.fd());
    EXPECT_EQ(fskit::rpc::FrameKind::Notification, notification.header.kind);
    EXPECT_EQ(
        fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);
    fskit::rpc::v1::InvalidationBatch batch;
    ASSERT_TRUE(batch.ParseFromString(notification.payload));
    received.insert(
        received.end(),
        batch.invalidations().begin(),
        batch.invalidations().end());
  }
  ASSERT_EQ(2, received.size());
  EXPECT_EQ(1, received[0].sequence());
  EXPECT_EQ(42, received[0].inode().inode());
  EXPECT_EQ(2, received[1].sequence());
  EXPECT_EQ("child", received[1].entry().name());

  fskit::rpc::v1::InvalidationAck acknowledgement;
  acknowledgement.set_highest_contiguous_sequence(2);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::InvalidationAck,
          0,
          acknowledgement.SerializeAsString(),
          {},
          fskit::rpc::FrameKind::Acknowledgement));
  std::move(completion).get(10s);
}

TEST_F(FSKitRpcChannelTest, invalidationsAreDeliveredWithoutAFence) {
  completeHello();

  channel_->invalidateInode(InodeNumber{42}, 0, 0);

  // The batch must arrive without anyone calling completeInvalidations().
  const auto notification = readResponse(clientSocket_.fd());
  ASSERT_EQ(fskit::rpc::FrameKind::Notification, notification.header.kind);
  ASSERT_EQ(fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);
  fskit::rpc::v1::InvalidationBatch batch;
  ASSERT_TRUE(batch.ParseFromString(notification.payload));
  ASSERT_EQ(1, batch.invalidations_size());
  EXPECT_EQ(1, batch.invalidations(0).sequence());
  EXPECT_EQ(42, batch.invalidations(0).inode().inode());

  fskit::rpc::v1::InvalidationAck acknowledgement;
  acknowledgement.set_highest_contiguous_sequence(1);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::InvalidationAck,
          0,
          acknowledgement.SerializeAsString(),
          {},
          fskit::rpc::FrameKind::Acknowledgement));

  // A later fence has nothing left to wait for.
  std::move(channel_->completeInvalidations()).get(10s);
}

TEST_F(FSKitRpcChannelTest, invalidationsOverTheFrameLimitArriveInFullBatches) {
  // Queued before Hello, so that the flush thread sends none of them and
  // they all reach one send.
  constexpr uint64_t kInvalidations = 600;
  const std::string name(255, 'x');
  for (uint64_t i = 0; i < kInvalidations; ++i) {
    channel_->invalidateEntry(InodeNumber{1}, PathComponentPiece{name});
  }
  // The smallest frame limit that the channel accepts, which holds fewer
  // than half of them.
  constexpr uint32_t kFrameBytes = 64 << 10;
  fskit::rpc::v1::HelloRequest hello;
  hello.set_minimum_version(1);
  hello.set_maximum_version(1);
  hello.set_features(fskit::rpc::kFeatureInvalidationAcks);
  hello.set_maximum_frame_bytes(kFrameBytes);
  hello.set_maximum_read_bytes(fskit::rpc::kMaximumReadBytes);
  hello.set_maximum_write_bytes(fskit::rpc::kMaximumWriteBytes);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Hello, 1, hello.SerializeAsString()));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);

  // The send blocks until the peer reads, so it runs on its own thread.
  auto fence = std::async(
      std::launch::async, [this] { return channel_->completeInvalidations(); });

  const size_t maximumPayload = kFrameBytes - fskit::rpc::kFrameHeaderSize;
  std::vector<fskit::rpc::v1::InvalidationBatch> batches;
  uint64_t received = 0;
  while (received < kInvalidations) {
    const auto notification = readResponse(clientSocket_.fd());
    ASSERT_EQ(
        fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);
    EXPECT_LE(notification.payload.size(), maximumPayload);
    auto& batch = batches.emplace_back();
    ASSERT_TRUE(batch.ParseFromString(notification.payload));
    for (const auto& invalidation : batch.invalidations()) {
      EXPECT_EQ(++received, invalidation.sequence());
    }
  }
  ASSERT_LT(1, batches.size());
  // No batch but the last has room for the invalidation after it.
  for (size_t i = 0; i + 1 < batches.size(); ++i) {
    auto extended = batches[i];
    *extended.add_invalidations() = batches[i + 1].invalidations(0);
    EXPECT_LT(maximumPayload, extended.ByteSizeLong());
  }

  fskit::rpc::v1::InvalidationAck acknowledgement;
  acknowledgement.set_highest_contiguous_sequence(kInvalidations);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::InvalidationAck,
          0,
          acknowledgement.SerializeAsString(),
          {},
          fskit::rpc::FrameKind::Acknowledgement));
  ASSERT_EQ(std::future_status::ready, fence.wait_for(10s));
  EXPECT_FALSE(fence.get().getTry(10s).hasException());
}

TEST_F(FSKitRpcChannelTimeoutTest, peerThatNeverAcknowledgesInvalidations) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto completion = channel_->completeInvalidations();
  const auto notification = readResponse(clientSocket_.fd());
  ASSERT_EQ(fskit::rpc::Opcode::InvalidationBatch, notification.header.opcode);

  EXPECT_EQ(ETIMEDOUT, systemErrorCode(std::move(completion).getTry(10s)));
  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  std::array<uint8_t, 1> byte;
  EXPECT_EQ(0, ::read(clientSocket_.fd(), byte.data(), byte.size()));
}

TEST_F(FSKitRpcChannelTimeoutTest, peerThatStopsReading) {
  completeHello();
  // Several MiB of invalidations, far more than the socket buffers hold; the
  // peer reads none of them.
  const std::string name(255, 'x');
  for (int i = 0; i < 20'000; ++i) {
    channel_->invalidateEntry(InodeNumber{1}, PathComponentPiece{name});
  }
  auto fence = std::async(
      std::launch::async, [this] { return channel_->completeInvalidations(); });

  ASSERT_EQ(std::future_status::ready, fence.wait_for(10s));
  EXPECT_TRUE(fence.get().getTry(10s).hasException());
  std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
}

TEST_F(FSKitRpcChannelTimeoutTest, fenceExpiresWhilePeerIsStillReading) {
  // Queue more than the socket buffers can hold before the sender starts.
  const std::string name(255, 'x');
  for (int i = 0; i < 20'000; ++i) {
    channel_->invalidateEntry(InodeNumber{1}, PathComponentPiece{name});
  }
  completeHello();

  auto fence = std::async(std::launch::async, [this] {
    return systemErrorCode(channel_->completeInvalidations().getTry(10s));
  });
  // Each read lets the sender make progress, but even after two seconds
  // most of the 5 MiB batch will still be queued. The fence expires at 250ms.
  std::array<uint8_t, 16 << 10> buffer;
  const auto limit = std::chrono::steady_clock::now() + 2s;
  size_t bytesRead = 0;
  while (fence.wait_for(20ms) != std::future_status::ready &&
         std::chrono::steady_clock::now() < limit) {
    if (isReadable(clientSocket_.fd(), 0ms)) {
      const auto n = ::read(clientSocket_.fd(), buffer.data(), buffer.size());
      if (n > 0) {
        bytesRead += static_cast<size_t>(n);
      }
    }
  }
  const auto status = fence.wait_for(0s);
  // Release the sender even if the deadline regresses.
  clientSocket_.close();
  EXPECT_GT(bytesRead, 0);
  ASSERT_EQ(std::future_status::ready, status);
  EXPECT_EQ(ETIMEDOUT, fence.get());
}

TEST_F(FSKitRpcChannelTest, takeoverNeedsHelloAndTheFsKitCapability) {
  EXPECT_FALSE(channel_->canTakeover(TakeoverCapabilities::FSKIT));
  EXPECT_FALSE(channel_->takeoverStop());
  completeHello();
  EXPECT_FALSE(channel_->canTakeover(
      kSupportedCapabilities & ~TakeoverCapabilities::FSKIT));
  EXPECT_TRUE(channel_->canTakeover(TakeoverCapabilities::FSKIT));
}

TEST_F(FSKitRpcChannelTest, handOffCarriesUnreadFramesToTheNextChannel) {
  completeHello();
  const auto initialContents = dispatcher_->contents();
  fskit::rpc::v1::WriteRequest write;
  write.set_inode(42);
  // Larger than the reader's buffer, so that the next channel reads it from
  // the carried bytes, its buffer and straight from the socket.
  const std::string data(20 << 10, 'w');
  const auto writeFrame =
      makeFrame(fskit::rpc::Opcode::Write, 4, write.SerializeAsString(), data);
  // Two whole frames and the first part of a third.
  const size_t cut = 1 << 10;
  auto unread = makeFrame(fskit::rpc::Opcode::Ping, 2);
  const auto ping = makeFrame(fskit::rpc::Opcode::Ping, 3);
  unread.insert(unread.end(), ping.begin(), ping.end());
  unread.insert(unread.end(), writeFrame.begin(), writeFrame.begin() + cut);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(stopWithBuffered(unread, takeoverData));

  // The old channel applied the Reclaim before the cut, served nothing after
  // it and wrote nothing.
  EXPECT_TRUE(dispatcher_->waitForReclaim(kBlockedReclaimInode, 1));
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 0ms));
  EXPECT_EQ(initialContents, dispatcher_->contents());
  EXPECT_EQ(unread, takeoverData.unreadBytes);

  resumeFromTakeover(std::move(takeoverData));
  writeAll(
      clientSocket_.fd(), std::span<const uint8_t>{writeFrame}.subspan(cut));
  std::multiset<uint64_t> answered;
  for (int response = 0; response < 3; ++response) {
    const auto answer = readResponse(clientSocket_.fd());
    EXPECT_EQ(0, answer.header.error);
    answered.insert(answer.header.requestId);
  }
  EXPECT_EQ((std::multiset<uint64_t>{2, 3, 4}), answered);
  EXPECT_EQ(data, dispatcher_->contents());
  // Nothing was served twice: the next answer is to the next request.
  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 5));
  EXPECT_EQ(5, readResponse(clientSocket_.fd()).header.requestId);
}

TEST_F(FSKitRpcChannelTest, takeoverNeedsClientMutationDeadlines) {
  fskit::rpc::v1::HelloRequest hello;
  ASSERT_TRUE(hello.ParseFromString(helloPayload()));
  hello.set_features(fskit::rpc::kFeatureInvalidationAcks);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Hello, 1, hello.SerializeAsString()));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  EXPECT_FALSE(channel_->takeoverStop());
}

TEST_F(FSKitRpcChannelTest, handOffSkipsAnExpiredRename) {
  completeHello();
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));

  fskit::rpc::v1::RenameRequest rename;
  rename.set_source_parent_inode(1);
  rename.set_source_name("child");
  rename.set_destination_parent_inode(1);
  rename.set_destination_name("renamed");
  rename.set_start_deadline_uptime_nanos(
      clock_gettime_nsec_np(CLOCK_UPTIME_RAW));
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 2, rename.SerializeAsString()));
  resumeFromTakeover(std::move(takeoverData));
  EXPECT_EQ(ETIMEDOUT, readResponse(clientSocket_.fd()).header.error);
  EXPECT_EQ(0, dispatcher_->renames());

  rename.set_start_deadline_uptime_nanos(std::numeric_limits<uint64_t>::max());
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Rename, 3, rename.SerializeAsString()));
  EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  EXPECT_EQ(1, dispatcher_->renames());
}

TEST_F(FSKitRpcChannelTest, frameOfTheMaximumSizeStartsInTheUnreadBytes) {
  completeHello();
  // A Write of the largest negotiated size, whose payload fills the frame to
  // the largest size a frame can have with a field that the parser skips.
  std::string raw(fskit::rpc::kMaximumWriteBytes, '\0');
  for (size_t i = 0; i < raw.size(); ++i) {
    raw[i] = static_cast<char>((i * 7) ^ (i >> 12));
  }
  fskit::rpc::v1::WriteRequest write;
  write.set_inode(42);
  auto payload = write.SerializeAsString();
  const size_t payloadBytes = fskit::rpc::kMaximumFrameBytes -
      fskit::rpc::kFrameHeaderSize - raw.size();
  // Field 15, length-delimited, with a length that takes four varint bytes.
  constexpr size_t kPaddingHeaderBytes = 5;
  auto padding = payloadBytes - payload.size() - kPaddingHeaderBytes;
  payload.push_back(static_cast<char>((15 << 3) | 2));
  for (int byte = 0; byte < 4; ++byte) {
    payload.push_back(
        static_cast<char>((padding & 0x7f) | (byte < 3 ? 0x80 : 0)));
    padding >>= 7;
  }
  ASSERT_EQ(0, padding);
  payload.resize(payloadBytes, 'p');
  const auto frame = makeFrame(fskit::rpc::Opcode::Write, 4, payload, raw);
  ASSERT_EQ(fskit::rpc::kMaximumFrameBytes, frame.size());

  const size_t cut = 4 << 10;
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(stopWithBuffered(
      std::span<const uint8_t>{frame}.first(cut), takeoverData));
  EXPECT_EQ(cut, takeoverData.unreadBytes.size());

  resumeFromTakeover(std::move(takeoverData));
  writeAll(clientSocket_.fd(), std::span<const uint8_t>{frame}.subspan(cut));
  const auto answer = readResponse(clientSocket_.fd());
  EXPECT_EQ(4, answer.header.requestId);
  ASSERT_EQ(0, answer.header.error);
  fskit::rpc::v1::WriteResponse written;
  ASSERT_TRUE(written.ParseFromString(answer.payload));
  EXPECT_EQ(raw.size(), written.written());
  EXPECT_TRUE(raw == dispatcher_->contents());
}

TEST_F(FSKitRpcChannelTest, frameThatStraddlesTheStopIsServedByTheOldChannel) {
  completeHello();
  const auto initialContents = dispatcher_->contents();
  fskit::rpc::v1::WriteRequest write;
  write.set_inode(42);
  const std::string data(64 << 10, 's');
  const auto frame =
      makeFrame(fskit::rpc::Opcode::Write, 10, write.SerializeAsString(), data);
  // More of the frame than the reader's buffer holds. Once the channel's end
  // of the socket holds none of it, the reader has received all of it, so it
  // has read the frame's header.
  const size_t first = 20 << 10;
  writeAll(clientSocket_.fd(), std::span<const uint8_t>{frame}.first(first));
  const auto deadline = std::chrono::steady_clock::now() + 10s;
  for (;;) {
    int queued = -1;
    ASSERT_EQ(0, ::ioctl(daemonFd_, FIONREAD, &queued));
    if (queued == 0) {
      break;
    }
    ASSERT_LT(std::chrono::steady_clock::now(), deadline);
    std::this_thread::yield();
  }
  ASSERT_TRUE(channel_->takeoverStop());
  writeAll(clientSocket_.fd(), std::span<const uint8_t>{frame}.subspan(first));

  const auto answer = readResponse(clientSocket_.fd());
  EXPECT_EQ(fskit::rpc::Opcode::Write, answer.header.opcode);
  EXPECT_EQ(10, answer.header.requestId);
  EXPECT_EQ(0, answer.header.error);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  EXPECT_TRUE(takeoverData.unreadBytes.empty());
  EXPECT_EQ(data, dispatcher_->contents());

  resumeFromTakeover(std::move(takeoverData));
  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 11));
  EXPECT_EQ(11, readResponse(clientSocket_.fd()).header.requestId);
  EXPECT_EQ(initialContents, dispatcher_->contents());
}

TEST_F(FSKitRpcChannelTest, handOffContinuesTheInvalidationSequence) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  ASSERT_NO_FATAL_FAILURE(readInvalidations(1, 2));
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kBlockedInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, getattr.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());

  ASSERT_TRUE(channel_->takeoverStop());
  // Sent after the stop request, so the next channel reads it.
  sendInvalidationAck(2);
  // Stands in for an invalidation that the request queues after the stop
  // request.
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  dispatcher_->releaseBlockedGetattrs();

  // The old channel answers the request and sends that invalidation before
  // it hands the session over.
  std::set<fskit::rpc::Opcode> opcodes;
  uint64_t sequence = 0;
  for (int frame = 0; frame < 2; ++frame) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    const auto answer = readResponse(clientSocket_.fd());
    opcodes.insert(answer.header.opcode);
    if (answer.header.opcode == fskit::rpc::Opcode::InvalidationBatch) {
      fskit::rpc::v1::InvalidationBatch batch;
      ASSERT_TRUE(batch.ParseFromString(answer.payload));
      ASSERT_EQ(1, batch.invalidations_size());
      sequence = batch.invalidations(0).sequence();
    }
  }
  EXPECT_EQ(
      (std::set{
          fskit::rpc::Opcode::GetAttributes,
          fskit::rpc::Opcode::InvalidationBatch}),
      opcodes);
  EXPECT_EQ(3, sequence);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  EXPECT_EQ(4, takeoverData.invalidationSequences.next);
  EXPECT_EQ(3, takeoverData.invalidationSequences.lastSent);
  EXPECT_EQ(0, takeoverData.invalidationSequences.acknowledged);

  resumeFromTakeover(std::move(takeoverData));
  // Waits for the acknowledgement of sequence 3, which the old channel sent.
  // An acknowledgement that the next channel refused would end the session
  // and fail the fence.
  auto fence = channel_->completeInvalidations();
  sendInvalidationAck(3);
  std::move(fence).get(10s);
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  ASSERT_NO_FATAL_FAILURE(readInvalidations(4, 4));
}

TEST_F(FSKitRpcChannelTest, fenceWaitingWhenTheReaderStopsFailsAtOnce) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto fence = channel_->completeInvalidations();
  ASSERT_NO_FATAL_FAILURE(readInvalidations(1, 1));
  // Holds the hand-off.
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kBlockedInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, getattr.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());

  ASSERT_TRUE(channel_->takeoverStop());
  // The fence fails while the request is still held.
  EXPECT_EQ(EIO, systemErrorCode(std::move(fence).getTry(10s)));
  EXPECT_FALSE(stopFuture_->isReady());

  dispatcher_->releaseBlockedGetattrs();
  EXPECT_EQ(10, readResponse(clientSocket_.fd()).header.requestId);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  // The session goes on in the next channel, which takes the
  // acknowledgement.
  resumeFromTakeover(std::move(takeoverData));
  auto resumedFence = channel_->completeInvalidations();
  sendInvalidationAck(1);
  std::move(resumedFence).get(10s);
}

TEST_F(FSKitRpcChannelTest, fenceAfterTheReaderStopsFailsAtOnce) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto first = channel_->completeInvalidations();
  ASSERT_NO_FATAL_FAILURE(readInvalidations(1, 1));
  // Holds the hand-off.
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kBlockedInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, getattr.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());
  ASSERT_TRUE(channel_->takeoverStop());
  // That fence fails once the reader has stopped.
  EXPECT_EQ(EIO, systemErrorCode(std::move(first).getTry(10s)));

  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  EXPECT_EQ(
      EIO, systemErrorCode(channel_->completeInvalidations().getTry(10s)));
  // Its invalidation is still sent, by this channel.
  ASSERT_NO_FATAL_FAILURE(readInvalidations(2, 2));
  dispatcher_->releaseBlockedGetattrs();
  EXPECT_EQ(10, readResponse(clientSocket_.fd()).header.requestId);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  EXPECT_EQ(3, takeoverData.invalidationSequences.next);
  EXPECT_EQ(2, takeoverData.invalidationSequences.lastSent);
}

TEST_F(
    FSKitRpcChannelTest,
    sessionWhoseReplyFailsDuringTheHandOffIsNotHandedOver) {
  completeHello();
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  auto fence = channel_->completeInvalidations();
  ASSERT_NO_FATAL_FAILURE(readInvalidations(1, 1));
  // Holds the hand-off.
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kBlockedInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 10, getattr.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());
  ASSERT_TRUE(channel_->takeoverStop());
  // The fence fails once the reader has stopped for the hand-off.
  EXPECT_EQ(EIO, systemErrorCode(std::move(fence).getTry(10s)));

  // The request's reply can't be written once the peer has closed.
  clientSocket_.close();
  dispatcher_->releaseBlockedGetattrs();

  auto stopData = waitForStop();
  EXPECT_TRUE(stopData->isUnmounted());
  EXPECT_FALSE(std::get<FSKitChannelData>(stopData->extractTakeoverInfo()).fd);
}

TEST_F(FSKitRpcChannelTest, unmountRacingTakeoverKeepsAHandedOffSocketOpen) {
  completeHello();
  ASSERT_TRUE(channel_->takeoverStop());
  channel_->unmount(UnmountOptions{}).get(10s);

  auto stopData = waitForStop();
  // The peer has read the Hello reply. Only EOF can make it readable now.
  EXPECT_EQ(stopData->isUnmounted(), isReadable(clientSocket_.fd(), 0ms));
}

TEST_F(FSKitRpcChannelTest, unreadBytesBeyondTheReaderBufferAreRefused) {
  completeHello();
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  // A daemon whose reader has a larger buffer could hand over more.
  takeoverData.unreadBytes.resize((16 << 10) + 1);

  EXPECT_EQ(
      EPROTONOSUPPORT,
      systemErrorCode(startFromTakeover(std::move(takeoverData)).getTry(10s)));
}

TEST_F(FSKitRpcChannelTest, handOffCarriesTheNegotiatedLimits) {
  fskit::rpc::v1::HelloRequest hello;
  ASSERT_TRUE(hello.ParseFromString(helloPayload()));
  hello.set_maximum_write_bytes(4);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Hello, 1, hello.SerializeAsString()));
  ASSERT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));

  // The next channel takes writes up to the size the extension agreed to,
  // and refuses larger ones.
  resumeFromTakeover(std::move(takeoverData));
  fskit::rpc::v1::WriteRequest write;
  write.set_inode(42);
  const auto payload = write.SerializeAsString();
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Write, 2, payload, "1234"));
  EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  writeAll(
      clientSocket_.fd(),
      makeFrame(fskit::rpc::Opcode::Write, 3, payload, "12345"));
  EXPECT_EQ(EINVAL, readResponse(clientSocket_.fd()).header.error);
}

TEST_F(FSKitRpcChannelTest, limitsOverThisDaemonsMaximaAreRefused) {
  completeHello();
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  // A daemon with larger maxima could have agreed to more.
  takeoverData.limits.writeBytes = fskit::rpc::kMaximumWriteBytes + 1;

  EXPECT_EQ(
      EPROTONOSUPPORT,
      systemErrorCode(startFromTakeover(std::move(takeoverData)).getTry(10s)));
}

TEST_F(FSKitRpcChannelTest, handOffNeedsNothingFromASilentPeer) {
  completeHello();
  // From here on the peer sends nothing, as a stopped extension.
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  EXPECT_TRUE(takeoverData.unreadBytes.empty());
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 0ms));

  // Neither channel writes anything for the hand-off: the first frame that
  // the peer reads answers its next request.
  resumeFromTakeover(std::move(takeoverData));
  writeAll(clientSocket_.fd(), makeFrame(fskit::rpc::Opcode::Ping, 2));
  const auto answer = readResponse(clientSocket_.fd());
  EXPECT_EQ(fskit::rpc::Opcode::Ping, answer.header.opcode);
  EXPECT_EQ(2, answer.header.requestId);
}

TEST_F(FSKitRpcChannelTest, malformedFrameDisconnectsSession) {
  const auto frame = fskit::rpc::encodeFrameHeader(
      fskit::rpc::FrameHeader{
          .kind = fskit::rpc::FrameKind::Request,
          .opcode = fskit::rpc::Opcode::Ping,
          .requestId = 1,
          .payloadLength = fskit::rpc::kMaximumFrameBytes,
      });

  writeAll(clientSocket_.fd(), frame);

  ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
  std::array<uint8_t, 1> byte;
  EXPECT_EQ(0, ::read(clientSocket_.fd(), byte.data(), byte.size()));
  auto stopData = std::move(*stopFuture_).get(10s);
  stopFuture_.reset();
  EXPECT_TRUE(stopData->isUnmounted());
}

TEST_F(FSKitRpcChannelTest, takeoverWithoutAPeerTimeoutClearsTheSendDeadline) {
  completeHello();
  ASSERT_TRUE(channel_->takeoverStop());
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  // A second descriptor of the socket, because the next channel owns the
  // first one.
  const auto socketCopy = takeoverData.fd.dup();
  const auto sendTimeout = [&socketCopy] {
    timeval value{.tv_sec = -1, .tv_usec = -1};
    socklen_t length = sizeof(value);
    EXPECT_EQ(
        0,
        getsockopt(socketCopy.fd(), SOL_SOCKET, SO_SNDTIMEO, &value, &length));
    return value;
  };
  EXPECT_EQ(
      std::chrono::duration_cast<std::chrono::seconds>(peerTimeout_).count(),
      sendTimeout().tv_sec);

  peerTimeout_ = 0ns;
  resumeFromTakeover(std::move(takeoverData));

  const auto cleared = sendTimeout();
  EXPECT_EQ(0, cleared.tv_sec);
  EXPECT_EQ(0, cleared.tv_usec);
}

TEST_F(FSKitRpcChannelTest, takeoverWaitsForPendingRequest) {
  completeHello();
  // Holds every dispatch thread, so that the pending getattr is still queued
  // when the reader stops.
  fskit::rpc::v1::GetAttributesRequest blocked;
  blocked.set_inode(kBlockedInode);
  const auto blockedPayload = blocked.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= 16; ++requestId) {
    writeAll(
        clientSocket_.fd(),
        makeFrame(
            fskit::rpc::Opcode::GetAttributes, requestId, blockedPayload));
  }
  fskit::rpc::v1::GetAttributesRequest getattr;
  getattr.set_inode(kPendingInode);
  writeAll(
      clientSocket_.fd(),
      makeFrame(
          fskit::rpc::Opcode::GetAttributes, 17, getattr.SerializeAsString()));
  ASSERT_NO_FATAL_FAILURE(waitForFramesRead());
  ASSERT_TRUE(channel_->takeoverStop());
  ASSERT_NO_FATAL_FAILURE(waitForInFlightWaiter());
  dispatcher_->releaseBlockedGetattrs();
  for (int reply = 0; reply < 16; ++reply) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  }
  ASSERT_TRUE(dispatcher_->waitForPendingCalls(1));
  // The request holds no thread, and the session still waits for it.
  EXPECT_FALSE(isReadable(clientSocket_.fd(), 0ms));
  EXPECT_FALSE(stopFuture_->isReady());
  // Stands in for an invalidation that the request queues.
  channel_->invalidateInode(InodeNumber{42}, 0, 0);
  dispatcher_->completePendingCall(0);

  // Both are written before the socket is handed over.
  std::set<fskit::rpc::Opcode> opcodes;
  for (int frame = 0; frame < 2; ++frame) {
    ASSERT_TRUE(isReadable(clientSocket_.fd(), 10s));
    opcodes.insert(readResponse(clientSocket_.fd()).header.opcode);
  }
  EXPECT_EQ(
      (std::set{
          fskit::rpc::Opcode::GetAttributes,
          fskit::rpc::Opcode::InvalidationBatch}),
      opcodes);
  FSKitChannelData takeoverData;
  ASSERT_NO_FATAL_FAILURE(handOff(takeoverData));
  EXPECT_EQ(1, takeoverData.invalidationSequences.lastSent);
}

} // namespace
} // namespace facebook::eden
