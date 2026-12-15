/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

package "facebook.com/common/rust/thrift/nativeclient/test"

namespace cpp2 facebook.rust.thrift.nativeclient.test
namespace rust nativeclient_test

exception TestException {
  1: string reason;
}

struct BlobReport {
  1: i64 size;
  2: i64 digest;
}

interaction Counter {
  i64 bump(1: i64 by);

  i64 total();
}

service NativeClientTest {
  performs Counter;

  string echo(1: string message);

  // @lint-ignore THRIFTCHECKS avoid-oneway-method (required to test oneway client behavior)
  oneway void ping();

  i64 pingCount();

  string throwDeclared(1: string reason) throws (1: TestException ex);

  string throwUndeclared(1: string reason);

  /// Fails the way SRProxy reports an error the caller's IDL has no name for:
  /// a `TestException` carrying `reason` is left, compact-serialized, in the
  /// `anyext`/`anyex` response headers, and an undeclared exception saying
  /// `forwarded: {reason}` is thrown. A rocket server turns that into
  /// `PayloadExceptionMetadata::anyException`; a THeader one sends the two
  /// headers as they are.
  string throwAny(1: string reason);

  binary makeBlob(1: i64 size);

  BlobReport inspectBlob(1: binary blob);

  binary echoBlob(1: binary payload);

  string echoHeader(1: string key);

  /// `CLIENT_TYPE` the server decided this connection is, so a test can
  /// tell a real THeader connection (0) from one that upgraded itself to
  /// rocket (9) behind the client's back.
  i32 clientType();

  void respondWithHeader(1: string key, 2: string value);

  i64, stream<i64> countTo(1: i64 limit);

  /// The initial response echoes `expected`, and the final response is the
  /// total length of everything the sink was fed -- so a client that dropped,
  /// reordered or corrupted an item is caught by the total, and one that mixed
  /// up the two responses is caught by the echo.
  i64, sink<string, i64> collect(1: i64 expected);

  /// A sink whose item type declares an exception, which travels as an
  /// ordinary payload rather than an ERROR frame. The final response is the
  /// count received before it arrived.
  i64, sink<string throws (1: TestException ex), i64> collectOrThrow(
    1: i64 expected,
  );

  /// A sink whose *final response* is declared to throw, so the exception
  /// comes back as the last payload with exception metadata on it.
  i64, sink<string, i64 throws (1: TestException ex)> collectThenThrow(
    1: string reason,
  );

  /// Both halves over one stream id. The initial response echoes `expected`,
  /// the stream counts down from it, and the sink takes strings so a client
  /// that crossed the two directions over fails on the first frame.
  i64, sink<string>, stream<i64> exchange(1: i64 expected);

  /// Reads whatever the descriptors passed with this request point at and
  /// returns their contents joined by `\n`, so a client that mispaired a
  /// descriptor batch with a request gets the wrong bytes back rather than a
  /// plausible-looking success. Unix socket only.
  string readPassedFds();

  void sleepMs(1: i64 millis);
}
