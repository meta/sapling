/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

#include <folly/File.h>
#include <folly/futures/Future.h>
#include <gtest/gtest.h>

#include <poll.h>
#include <sys/socket.h>
#include <unistd.h>
#include <algorithm>
#include <array>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <mutex>
#include <optional>
#include <set>
#include <span>
#include <vector>

#include "eden/common/utils/ProcessInfoCache.h"
#include "eden/fs/fskit/FSKitDispatcher.h"
#include "eden/fs/fskit/rpc/FSKitRpc.pb.h"
#include "eden/fs/fskit/rpc/FSKitRpcChannel.h"
#include "eden/fs/fskit/rpc/FSKitRpcProtocol.h"
#include "eden/fs/inodes/InodeMetadata.h"

namespace facebook::eden {
namespace {

using namespace std::chrono_literals;

// getattr of this inode holds its dispatch thread until
// releaseBlockedGetattrs().
constexpr uint64_t kBlockedInode = 7;

class MetadataDispatcher final : public FSKitDispatcher {
 public:
  MetadataDispatcher() : FSKitDispatcher{EdenStatsPtr{}} {
    root_.st_ino = 1;
    root_.st_mode = S_IFDIR | 0755;
    root_.st_nlink = 2;
    child_.st_ino = 42;
    child_.st_mode = S_IFREG | 0644;
    child_.st_nlink = 1;
    child_.st_size = 12;
  }

  ImmediateFuture<struct stat> getattr(
      InodeNumber ino,
      const ObjectFetchContextPtr& /*context*/) override {
    std::unique_lock lock{mutex_};
    if (ino == InodeNumber{kBlockedInode}) {
      blockedGetattrsCondition_.wait(
          lock, [this] { return blockedGetattrsReleased_; });
      return child_;
    }
    if (ino == InodeNumber{1}) {
      return root_;
    }
    if (ino == InodeNumber{42}) {
      return child_;
    }
    throw std::system_error(ENOENT, std::generic_category());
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

  ImmediateFuture<std::string> readlink(
      InodeNumber,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<ReadRes>
  read(InodeNumber, size_t, FileOffset, const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<size_t> write(
      InodeNumber,
      std::unique_ptr<folly::IOBuf>,
      FileOffset,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<folly::Unit>
  fsync(InodeNumber, bool, const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<std::tuple<InodeNumber, struct stat>> create(
      InodeNumber,
      PathComponent,
      mode_t,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<std::tuple<InodeNumber, struct stat>> mkdir(
      InodeNumber,
      PathComponent,
      mode_t,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<std::tuple<InodeNumber, struct stat>> symlink(
      InodeNumber,
      PathComponent,
      folly::StringPiece,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<std::tuple<InodeNumber, struct stat>> mknod(
      InodeNumber,
      PathComponent,
      mode_t,
      dev_t,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<folly::Unit>
  unlink(InodeNumber, PathComponent, const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<folly::Unit>
  rmdir(InodeNumber, PathComponent, const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<RenameRes> rename(
      InodeNumber,
      PathComponent,
      InodeNumber,
      PathComponent,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  ImmediateFuture<ReaddirRes> readdir(
      InodeNumber,
      FileOffset,
      uint32_t,
      ReaddirBudget,
      uint64_t,
      const ObjectFetchContextPtr&) override {
    unsupported();
  }

  void reclaim(InodeNumber ino, uint64_t count) override {
    {
      std::lock_guard guard{mutex_};
      reclaimed_.emplace_back(ino.get(), count);
    }
    reclaimedCondition_.notify_all();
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

  void releaseBlockedGetattrs() {
    {
      std::lock_guard guard{mutex_};
      blockedGetattrsReleased_ = true;
    }
    blockedGetattrsCondition_.notify_all();
  }

 private:
  [[noreturn]] static void unsupported() {
    throw std::system_error(ENOTSUP, std::generic_category());
  }

  std::mutex mutex_;
  std::condition_variable reclaimedCondition_;
  std::condition_variable blockedGetattrsCondition_;
  bool blockedGetattrsReleased_{false};
  struct stat root_{};
  struct stat child_{};
  std::vector<std::pair<uint64_t, uint64_t>> reclaimed_;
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
    std::string_view payload = {}) {
  const auto header = fskit::rpc::encodeFrameHeader(
      fskit::rpc::FrameHeader{
          .kind = fskit::rpc::FrameKind::Request,
          .opcode = opcode,
          .requestId = requestId,
          .payloadLength = static_cast<uint32_t>(payload.size()),
      });
  std::vector<uint8_t> frame(header.begin(), header.end());
  frame.insert(frame.end(), payload.begin(), payload.end());
  return frame;
}

struct Response {
  fskit::rpc::FrameHeader header;
  std::string payload;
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
  return Response{decoded.header, std::move(payload)};
}

class FSKitRpcChannelTest : public ::testing::Test {
 protected:
  void SetUp() override {
    int sockets[2];
    ASSERT_EQ(0, socketpair(AF_UNIX, SOCK_STREAM, 0, sockets));
    auto dispatcher = std::make_unique<MetadataDispatcher>();
    dispatcher_ = dispatcher.get();
    channel_.reset(new FSKitRpcChannel(
        folly::File{sockets[0], true},
        std::move(dispatcher),
        std::make_shared<ProcessInfoCache>(),
        peerTimeout_));
    clientSocket_ = folly::File{sockets[1], true};
    stopFuture_.emplace(channel_->initialize().get());
  }

  void TearDown() override {
    clientSocket_.close();
    if (stopFuture_) {
      std::move(*stopFuture_).get(10s);
    }
    channel_.reset();
  }

  std::string helloPayload() {
    fskit::rpc::v1::HelloRequest hello;
    hello.set_minimum_version(1);
    hello.set_maximum_version(1);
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

  std::chrono::nanoseconds peerTimeout_{1min};
  folly::File clientSocket_;
  MetadataDispatcher* dispatcher_;
  std::unique_ptr<FSKitRpcChannel, FsChannelDeleter> channel_;
  std::optional<FsChannel::StopFuture> stopFuture_;
};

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

TEST_F(FSKitRpcChannelTest, reclaimWhileDispatchPoolIsFull) {
  completeHello();
  // Fill the 16 dispatch threads and the 64-slot queue behind them.
  constexpr uint64_t kPoolCapacity = 16 + 64;
  fskit::rpc::v1::GetAttributesRequest getattrRequest;
  getattrRequest.set_inode(kBlockedInode);
  const auto getattrPayload = getattrRequest.SerializeAsString();
  for (uint64_t requestId = 1; requestId <= kPoolCapacity; ++requestId) {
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
  for (uint64_t requestId = 1; requestId <= kPoolCapacity; ++requestId) {
    EXPECT_EQ(0, readResponse(clientSocket_.fd()).header.error);
  }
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

} // namespace
} // namespace facebook::eden
