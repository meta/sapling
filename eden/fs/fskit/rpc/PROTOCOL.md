# FSKit RPC protocol v1

FSKit RPC is the versioned transport between the FSKit extension's Swift
`EdenClient` boundary and the daemon. Apple FSKit objects never cross the
daemon boundary.

Messages are Protobuf, and the schema is `FSKitRpc.proto`. Protobuf was chosen
over Thrift because Thrift's Swift support is experimental.

## Frame

Every frame begins with this 32-byte little-endian header:

| Offset | Size | Field |
| ---: | ---: | --- |
| 0 | 4 | magic (`ERPC`) |
| 4 | 2 | protocol version |
| 6 | 1 | frame kind |
| 7 | 1 | reserved, zero |
| 8 | 2 | opcode |
| 10 | 2 | flags |
| 12 | 8 | request ID |
| 20 | 4 | payload length (Protobuf message) |
| 24 | 4 | raw length (bulk bytes after the payload) |
| 28 | 4 | positive errno, zero on success |

The Protobuf payload carries metadata; file contents ride after it as raw
frame bytes so neither side serializes, parses, or copies bulk data through
Protobuf. Version 1 permits a nonzero raw length only on Read responses and
Write requests; every other frame must set zero. Frames are capped at 4 MiB
including the header, and version 1 limits both reads and writes to 1 MiB of
raw bytes. The header codec enforces the 4 MiB frame cap; the session layer
enforces the per-opcode raw-length rule and the negotiated read/write limits.
Request IDs allow replies to arrive out of order. A request with request ID 0
is one-way, so the receiver sends no reply. The extension sends Reclaim this
way.

A decoder rejects a header whose protocol version is not its own. Hello frames
therefore always carry version 1, whatever versions the Hello offers, so that a
later version can still negotiate with a version 1 peer.

## Operations

Version 1 assigns stable opcodes for Hello/Ping; metadata and directory
operations; file data; create, remove, and rename operations; batched reclaim;
and invalidation batches/acknowledgements. Directory results carry an exact EOF,
verifier, cookies, types, and optional attributes. Mutation responses carry the
child, parent, removed, moved, and overwritten attributes needed by FSKit. A
Lookup response carries the name as the directory stores it (`name`) when that
is not the requested name byte for byte, as on a case-insensitive mount.

Remove, Rmdir, and Rename requests name their items by directory and name, and
the daemon acts on what those names hold when the request runs. After a checkout
that can be another inode than the one the kernel looked up, so the inode
numbers in a response can differ from the extension's items. The removed and
overwritten attributes in a response are those of the items under the names,
read before the operation, and the parent attributes are read after it. The
moved attributes are read after the rename, and are the ones from before it only
when that read fails.

The initial Hello exchange advertises protocol version, feature bits, and the
three size limits. The mount fails when this exchange cannot complete.

## Session core

`FSKitRpcChannel` owns one connected stream socket, a single framing reader,
and sixteen dispatch workers, the same count as FuseChannel. Once
`fschannel:max-inflight-requests` requests (80 or more) are unanswered, it
holds the next request it reads and reads nothing behind it until one of them
finishes. A request that waits on a fetch holds no worker. Its reply is
written from a continuation. Replies are written under one lock and may
complete out of request order. A valid opcode that the channel does not serve
returns `EOPNOTSUPP`. Malformed frames close the session.

The Swift `FSKitRpcClient` performs the Hello exchange during connection,
matches replies by request ID, uses a 120-second default timeout, and wakes all
pending callers on disconnect. The channel and client remain unreachable from
mount configuration at this stage.

## Invalidations

The daemon assigns a monotonically increasing sequence to each inode or entry
invalidation and sends ordered notification batches promptly from a dedicated
flush thread — delivery latency is the extension's cache-staleness window, so
batches do not wait for a `completeInvalidations()` fence. The extension processes
those batches on one serial queue and sends the highest-contiguous-sequence ACK
only after every affected live item has completed `setCacheState(.revoke)`.
`completeInvalidations()` waits for that ACK, and a disconnect fails outstanding
fences rather than treating unsent or unobserved invalidations as complete. A
fence left unacknowledged for `fskit:rpc-peer-timeout` (one minute by default)
fails with `ETIMEDOUT` and disconnects the session; otherwise a wedged
extension would hang checkout and takeover indefinitely. The same timeout
bounds each daemon send: a peer that accepts no bytes of a reply or
notification for that long is disconnected, which fails outstanding fences.

## Graceful takeover

The extension takes no part in a graceful restart, and the RPC protocol has no
message for one. The daemons negotiate FSKit takeover in their takeover
capability exchange, and a receiving daemon without it is refused before
shutdown begins.

Takeover requires the extension to advertise mutation deadlines (feature bit
2) at Hello. On requests that write file data or change metadata or names,
the extension sends its reply deadline in `start_deadline_uptime_nanos`,
using the shared macOS uptime clock (`CLOCK_UPTIME_RAW`). If that deadline
has passed when the daemon dispatches the request, it replies with
`ETIMEDOUT` before starting the mutation. This covers requests left in the
socket or the old reader's buffer. A mutation already in progress can finish.

The old daemon's reader stops before the first byte of a frame. It looks for
the stop before every frame, so an extension that keeps sending cannot keep it
reading. A frame whose first byte it has read is read in full and served by the
old daemon. The old daemon then fails the invalidation fences that wait, and
every later fence at once, because their ACKs go to the receiving daemon;
invalidations are still sent. It waits for the requests it read, with no
deadline, sends the invalidations that are queued, stops its invalidation queue
and writes nothing more. It transfers the still-connected socket with the RPC
version, the negotiated feature bits and size limits, the bytes its reader
received and did not read (whole frames, the start of a frame, or both), and
three invalidation sequence numbers: the next one, the last one sent and the
highest one acknowledged.

The receiving daemon, or the old daemon itself after a takeover fails, reads
those bytes first and then the socket, and numbers its invalidations on from
the next sequence. It accepts the ACK of a batch that the old daemon sent. So
the extension sees one contiguous sequence, and each request is answered once:
by the old daemon if it read the request's first byte, otherwise by the
receiving one. A session that the old daemon saw end before the transfer, at
the end of the stream or in a read or a write that failed, is not handed over:
it ends in the old daemon. Otherwise, when the extension closes the socket
after the reader has stopped, the receiving daemon finds the end of the stream
and ends the session. The daemon sends no invalidation batch ahead of its Hello
response.
