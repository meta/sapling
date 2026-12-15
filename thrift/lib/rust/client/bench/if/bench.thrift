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

package "facebook.com/common/rust/thrift/nativeclient/bench"

include "thrift/annotation/cpp.thrift"

namespace cpp2 common.rust.thrift.nativeclient.bench

cpp_include "folly/io/IOBuf.h"

// The server side of the benchmark should cost as close to nothing as
// possible, so that what the numbers show is the client. An IOBuf payload lets
// the handler hand the request straight back without copying it, and the
// annotation is cpp-only, so the Rust clients still see a plain `binary`.
@cpp.Type{name = "folly::IOBuf"}
typedef binary Payload

// Every method runs on the IO thread. A queued handler would add a thread hop
// and latency which neither client is responsible for.
service BenchService {
  @cpp.ProcessInEbThreadUnsafe
  Payload echo(1: Payload payload);

  // Large request, tiny response, so a large-payload result can be attributed
  // to the send path rather than to the receive path. Returns the byte count
  // it was given.
  @cpp.ProcessInEbThreadUnsafe
  i64 sink(1: Payload payload);

  // The mirror of `sink`, tiny request, large response.
  @cpp.ProcessInEbThreadUnsafe
  Payload source(1: i64 size);
}
