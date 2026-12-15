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

package "facebook.com/common/rust/thrift/nativeclient/examples"

namespace cpp2 facebook.rust.thrift.nativeclient.examples
namespace rust nativeclient_example

/// Why `fail` refused.
exception Refusal {
  1: string reason;
}

/// How `fail` fails.
enum Failure {
  /// Throws the `Refusal` that `fail` declares.
  REFUSE = 1,
  /// Throws an exception `fail` does not declare.
  CRASH = 2,
  /// Sheds the call, as an overloaded server does.
  SHED = 3,
  /// Answers after a second, longer than a short timeout waits.
  STALL = 4,
}

/// A running total that lasts as long as the client holds the interaction.
interaction Tally {
  i64 add(1: i64 amount);
}

service Example {
  performs Tally;

  // returns `message` verbatim
  string echo(1: string message);

  /// `line` streamed back one word at a time.
  stream<string> words(1: string line);

  /// How many items the sink was fed.
  sink<string, i64> count();

  /// Each item sent comes back in upper case.
  sink<string>, stream<string> shout();

  /// Fails as asked.
  void fail(1: Failure how) throws (1: Refusal refusal);
}
