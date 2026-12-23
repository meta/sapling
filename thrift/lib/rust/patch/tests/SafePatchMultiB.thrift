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

include "thrift/lib/rust/patch/tests/SafePatchMultiA.thrift"

package "facebook.com/thrift/rust/patch/test/safe_patch_multi"

namespace rust fbthrift_safe_patch_test_multi.b

union MultiB {
  1: string text;
  2: SafePatchMultiA.MultiA nested;
}
