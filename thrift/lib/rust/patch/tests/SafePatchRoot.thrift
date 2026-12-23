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

include "thrift/annotation/cpp.thrift"
include "thrift/annotation/rust.thrift"
include "thrift/annotation/thrift.thrift"
include "thrift/lib/thrift/patch.thrift"
include "thrift/lib/rust/patch/tests/SafePatchIncluded.thrift"

package "facebook.com/thrift/rust/patch/test/safe_patch_root"

namespace cpp2 facebook.thrift.rust.patch.test.safe_patch_root
namespace rust fbthrift_safe_patch_test_root

enum Mode {
  OFF = 0,
  ON = 1,
}

typedef i32 Count

@rust.NewType
typedef i64 WrappedId

struct LocalNode {
  1: string name;
  2: i32 weight;
}

@rust.Name{name = "RenamedNode"}
struct OriginalNode {
  1: i16 value;
}

@patch.AssignOnlyPatch
struct AssignOnlyPayload {
  1: string opaque;
  2: i32 version;
}

exception UnrelatedError {
  1: string message;
}

@patch.GeneratePatchNew
struct Root {
  1: bool enabled;
  2: Count count;
  3: string name;
  4: binary payload;
  5: Mode mode;
  6: list<i64> values;
  7: set<string> labels;
  8: map<string, SafePatchIncluded.IncludedNode> nodes;
  9: LocalNode local_node;
  10: SafePatchIncluded.IncludedChoice included_choice;
  // @lint-ignore THRIFTCHECKS bad-key-type: Intentional SafePatch coverage for float set keys.
  11: set<float> float_values;
  // @lint-ignore THRIFTCHECKS bad-key-type: Intentional SafePatch coverage for double map keys.
  12: map<double, string> names_by_score;
  13: OriginalNode renamed_node;
  @rust.Box
  14: optional LocalNode boxed_node;
  15: WrappedId wrapped_id;
  16: AssignOnlyPayload assign_only_field;
  @patch.AssignOnlyPatch
  17: map<string, i32> assign_only_map;
  @cpp.Name{value = "new_val"}
  18: string new;
  @cpp.Name{value = "return_val"}
  19: string return;
  20: SafePatchIncluded.IncludedNewType included_new_type;
  @thrift.TerseWrite
  21: i32 terse_count;
}

@patch.GeneratePatchNew
@rust.Name{name = "RenamedRoot"}
struct OriginalRoot {
  1: i32 value;
}

@patch.GeneratePatchNew
@patch.AssignOnlyPatch
struct AssignOnlyRoot {
  1: string content;
}

@patch.GeneratePatchNew
union RootChoice {
  1: string text;
  2: SafePatchIncluded.IncludedNode node;
}
