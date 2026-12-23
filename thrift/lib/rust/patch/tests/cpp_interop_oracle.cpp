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

#include <algorithm>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <iostream>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <folly/FileUtil.h>
#include <folly/io/IOBuf.h>
#include <folly/lang/Hint.h>
#include <thrift/lib/cpp/Field.h>
#include <thrift/lib/cpp2/FieldRef.h>
#include <thrift/lib/cpp2/Thrift.h>
#include <thrift/lib/cpp2/patch/DynamicPatch.h>
#include <thrift/lib/cpp2/protocol/CompactProtocol.h>
#include <thrift/lib/cpp2/protocol/Object.h>
#include <thrift/lib/cpp2/protocol/Serializer.h>
#include <thrift/lib/cpp2/type/Protocol.h>
#include <thrift/lib/cpp2/type/Tag.h>
#include <thrift/lib/cpp2/type/Type.h>
#include <thrift/lib/rust/patch/tests/gen-cpp2/SafePatchIncluded_types.h>
#include <thrift/lib/rust/patch/tests/gen-cpp2/SafePatchRoot_types.h>
#include <thrift/lib/thrift/gen-cpp2/any_rep_types.h>
#include <thrift/lib/thrift/gen-cpp2/any_types.h>
#include <thrift/lib/thrift/gen-cpp2/patch_types.h>
#include <thrift/lib/thrift/gen-cpp2/protocol_detail_types.h>
#include <thrift/lib/thrift/gen-cpp2/protocol_types.h>
#include <thrift/lib/thrift/gen-cpp2/standard_types.h>
#include <thrift/lib/thrift/gen-cpp2/type_types.h>

namespace {

using apache::thrift::CompactSerializer;
using apache::thrift::FieldId;
using apache::thrift::protocol::DynamicListPatch;
using apache::thrift::protocol::DynamicMapPatch;
using apache::thrift::protocol::DynamicPatch;
using apache::thrift::protocol::DynamicSetPatch;
using apache::thrift::protocol::DynamicStructPatch;
using apache::thrift::protocol::DynamicUnionPatch;
using apache::thrift::protocol::Object;
using apache::thrift::protocol::Value;
using apache::thrift::type::AnyStruct;
using apache::thrift::type::StandardProtocol;
using apache::thrift::type::Type;
using facebook::thrift::rust::patch::test::safe_patch_root::Root;

std::string readFileOrDie(const char* path) {
  std::string buf;
  if (!folly::readFile(path, buf)) {
    std::cerr << "failed to read file: " << path << "\n";
    std::exit(2);
  }
  return buf;
}

void writeFileOrDie(const char* path, const std::string& data) {
  if (!folly::writeFile(data, path)) {
    std::cerr << "failed to write file: " << path << "\n";
    std::exit(2);
  }
}

// Mode 1: apply <safe_patch_any_compact_file> <target_compact_file>
// <out_compact_file> Decodes a Rust-produced SafePatch Any using C++
// DynamicPatch::fromSafePatch and applies it directly to Compact serialized
// target bytes (preserving unknown fields).
int runApply(const char* anyPath, const char* targetPath, const char* outPath) {
  const auto anyBytes = readFileOrDie(anyPath);
  const auto targetBytes = readFileOrDie(targetPath);

  AnyStruct anyStruct;
  CompactSerializer::deserialize(anyBytes, anyStruct);

  const auto patch = DynamicPatch::fromSafePatch(anyStruct);

  AnyStruct targetAny;
  targetAny.type() = Type::get<apache::thrift::type::struct_t<Root>>();
  targetAny.protocol() = StandardProtocol::Compact;
  targetAny.data() =
      *folly::IOBuf::copyBuffer(targetBytes.data(), targetBytes.size());
  patch.applyToDataFieldInsideAny(targetAny);

  writeFileOrDie(outPath, targetAny.data()->to<std::string>());
  return 0;
}

// Mode 2: produce <out_safe_patch_any_compact_file>
// Builds a multi-operation DynamicStructPatch in C++ and serializes it with
// C++ DynamicPatch::toSafePatch so Rust can decode and apply it.
int runProduce(const char* outPath) {
  DynamicStructPatch rootPatch;

  // 1: bool enabled -> invert
  {
    apache::thrift::op::BoolPatch bp;
    bp.invert();
    rootPatch.patchIfSet(FieldId{1}).merge(DynamicPatch{std::move(bp)});
  }

  // 2: i32 count -> add 7
  {
    apache::thrift::op::I32Patch ip;
    ip.add(7);
    rootPatch.patchIfSet(FieldId{2}).merge(DynamicPatch{std::move(ip)});
  }

  // 3: string name -> prepend "[" + append "]"
  {
    apache::thrift::op::BinaryPatch sp;
    sp.prepend("[");
    sp.append("]");
    rootPatch.patchIfSet(FieldId{3}).merge(DynamicPatch{std::move(sp)});
  }

  // 6: list<i64> values -> append 99
  {
    DynamicListPatch lp;
    Value elem;
    elem.emplace_i64(99);
    lp.append(elem);
    rootPatch.patchIfSet(FieldId{6}).merge(DynamicPatch{std::move(lp)});
  }

  // 7: set<string> labels -> remove "drop", add "from_cpp"
  {
    DynamicSetPatch sp;
    Value drop;
    drop.emplace_binary(*folly::IOBuf::copyBuffer("drop"));
    sp.remove(drop);
    Value added;
    added.emplace_binary(*folly::IOBuf::copyBuffer("from_cpp"));
    sp.add(added);
    rootPatch.patchIfSet(FieldId{7}).merge(DynamicPatch{std::move(sp)});
  }

  // 8: map<string, IncludedNode> nodes -> patch existing "k1".value += 100,
  // remove "k_rm"
  {
    DynamicMapPatch mp;
    Value k1;
    k1.emplace_binary(*folly::IOBuf::copyBuffer("k1"));
    DynamicStructPatch nodePatch;
    apache::thrift::op::I32Patch addVal;
    addVal.add(100);
    nodePatch.patchIfSet(FieldId{1}).merge(DynamicPatch{std::move(addVal)});
    mp.patchByKey(k1, DynamicPatch{std::move(nodePatch)});

    Value kRm;
    kRm.emplace_binary(*folly::IOBuf::copyBuffer("k_rm"));
    mp.remove(kRm);
    rootPatch.patchIfSet(FieldId{8}).merge(DynamicPatch{std::move(mp)});
  }

  // 9: nested LocalNode -> patch name append "_cpp"
  {
    DynamicStructPatch localPatch;
    apache::thrift::op::BinaryPatch namePatch;
    namePatch.append("_cpp");
    localPatch.patchIfSet(FieldId{1}).merge(DynamicPatch{std::move(namePatch)});
    rootPatch.patchIfSet(FieldId{9}).merge(DynamicPatch{std::move(localPatch)});
  }

  // 10: nested union IncludedChoice -> ensure arm 2 (number = 42)
  {
    DynamicUnionPatch choicePatch;
    Value num;
    num.emplace_i64(42);
    choicePatch.ensure(FieldId{2}, num);
    rootPatch.patchIfSet(FieldId{10})
        .merge(DynamicPatch{std::move(choicePatch)});
  }

  DynamicPatch dyn{std::move(rootPatch)};
  const auto anyStruct =
      dyn.toSafePatch(Type::get<apache::thrift::type::struct_t<Root>>());
  std::string outBytes;
  CompactSerializer::serialize(anyStruct, &outBytes);
  writeFileOrDie(outPath, outBytes);
  return 0;
}

template <class Fn>
double benchNs(std::size_t iters, Fn&& fn) {
  for (std::size_t i = 0; i < std::max<std::size_t>(iters / 10, 10); ++i) {
    fn();
  }
  std::vector<double> samples;
  samples.reserve(7);
  for (int s = 0; s < 7; ++s) {
    const auto start = std::chrono::steady_clock::now();
    for (std::size_t i = 0; i < iters; ++i) {
      fn();
    }
    const auto elapsed = std::chrono::duration_cast<std::chrono::nanoseconds>(
                             std::chrono::steady_clock::now() - start)
                             .count();
    samples.push_back(
        static_cast<double>(elapsed) / static_cast<double>(iters));
  }
  std::sort(samples.begin(), samples.end());
  return samples[3];
}

// Mode 3: bench
// Head-to-head C++ DynamicPatch benchmark on the exact same `Root` schema and
// operations as `safe_patch_bench.rs`.
int runBench() {
  const double oneFieldNs = benchNs(50000, [] {
    DynamicStructPatch p;
    apache::thrift::op::I32Patch add1;
    add1.add(1);
    p.patchIfSet(FieldId{2}).merge(DynamicPatch{std::move(add1)});
    folly::compiler_must_not_elide(p);
  });

  const double hundredOpsNs = benchNs(5000, [] {
    DynamicStructPatch p;
    for (int i = 0; i < 100; ++i) {
      apache::thrift::op::I32Patch add1;
      add1.add(1);
      p.patchIfSet(FieldId{2}).merge(DynamicPatch{std::move(add1)});
    }
    folly::compiler_must_not_elide(p);
  });

  std::vector<Value> keys;
  keys.reserve(1000);
  for (int i = 0; i < 1000; ++i) {
    char buf[32];
    std::snprintf(buf, sizeof(buf), "entry_%04d", i);
    Value k;
    k.emplace_binary(*folly::IOBuf::copyBuffer(buf));
    keys.push_back(std::move(k));
  }
  Object nodeObj;
  nodeObj[FieldId{1}].emplace_i32(42);
  nodeObj[FieldId{2}].emplace_binary(*folly::IOBuf::copyBuffer("t"));
  Value nodeVal;
  nodeVal.emplace_object(std::move(nodeObj));

  const double thousandMapNs = benchNs(200, [&] {
    DynamicStructPatch p;
    DynamicMapPatch mp;
    for (const auto& k : keys) {
      mp.put(k, nodeVal);
    }
    p.patchIfSet(FieldId{8}).merge(DynamicPatch{std::move(mp)});
    folly::compiler_must_not_elide(p);
  });

  DynamicStructPatch patch;
  {
    apache::thrift::op::I32Patch add5;
    add5.add(5);
    patch.patchIfSet(FieldId{2}).merge(DynamicPatch{std::move(add5)});
    apache::thrift::op::BinaryPatch app;
    app.append("_ok");
    patch.patchIfSet(FieldId{3}).merge(DynamicPatch{std::move(app)});
  }
  DynamicPatch dyn{patch};
  const auto safePatchAny =
      dyn.toSafePatch(Type::get<apache::thrift::type::struct_t<Root>>());
  const auto prepared = DynamicPatch::fromSafePatch(safePatchAny);

  Root base;
  base.count() = 10;
  base.name() = "hello";
  facebook::thrift::rust::patch::test::safe_patch_included::IncludedNode node;
  node.value() = 42;
  node.tag() = "t";
  base.nodes()->emplace("a", std::move(node));
  std::string compactSmall;
  CompactSerializer::serialize(base, &compactSmall);

  const double decodeOnceSmallNs = benchNs(20000, [&] {
    AnyStruct targetAny;
    targetAny.type() = Type::get<apache::thrift::type::struct_t<Root>>();
    targetAny.protocol() = StandardProtocol::Compact;
    targetAny.data() =
        *folly::IOBuf::copyBuffer(compactSmall.data(), compactSmall.size());
    prepared.applyToDataFieldInsideAny(targetAny);
    folly::compiler_must_not_elide(targetAny);
  });

  Object obj64k = apache::thrift::protocol::parseObject<
      apache::thrift::CompactProtocolReader>(
      *folly::IOBuf::copyBuffer(compactSmall.data(), compactSmall.size()));
  std::string unkBlob(64 * 1024, '\xAB');
  obj64k[FieldId{9999}].emplace_binary(
      *folly::IOBuf::copyBuffer(unkBlob.data(), unkBlob.size()));
  auto compact64kBuf = apache::thrift::protocol::serializeObject<
      apache::thrift::CompactProtocolWriter>(obj64k);
  const std::string compact64k = compact64kBuf->to<std::string>();

  const double decodeOnce64kNs = benchNs(5000, [&] {
    AnyStruct targetAny;
    targetAny.type() = Type::get<apache::thrift::type::struct_t<Root>>();
    targetAny.protocol() = StandardProtocol::Compact;
    targetAny.data() =
        *folly::IOBuf::copyBuffer(compact64k.data(), compact64k.size());
    prepared.applyToDataFieldInsideAny(targetAny);
    folly::compiler_must_not_elide(targetAny);
  });

  const double toSafePatchNs = benchNs(50000, [&] {
    auto sp =
        dyn.toSafePatch(Type::get<apache::thrift::type::struct_t<Root>>());
    folly::compiler_must_not_elide(sp);
  });

  const double fromSafePatchNs = benchNs(50000, [&] {
    auto p = DynamicPatch::fromSafePatch(safePatchAny);
    folly::compiler_must_not_elide(p);
  });

  std::printf("cpp_1_field_builder_ns:      %.1f\n", oneFieldNs);
  std::printf("cpp_100_ops_builder_us:      %.2f\n", hundredOpsNs / 1000.0);
  std::printf("cpp_1000_map_put_builder_us: %.2f\n", thousandMapNs / 1000.0);
  std::printf("cpp_to_safe_patch_ns:        %.1f\n", toSafePatchNs);
  std::printf("cpp_from_safe_patch_ns:      %.1f\n", fromSafePatchNs);
  std::printf(
      "cpp_decode_once_compact_us:  %.2f\n", decodeOnceSmallNs / 1000.0);
  std::printf("cpp_decode_once_64k_unk_us:  %.2f\n", decodeOnce64kNs / 1000.0);
  return 0;
}

} // namespace

int main(int argc, char** argv) {
  if (argc == 5 && std::string(argv[1]) == "apply") {
    return runApply(argv[2], argv[3], argv[4]);
  }
  if (argc == 3 && std::string(argv[1]) == "produce") {
    return runProduce(argv[2]);
  }
  if (argc == 2 && std::string(argv[1]) == "bench") {
    return runBench();
  }
  std::cerr << "Usage:\n"
            << "  cpp_interop_oracle apply <any_in> <target_in> <out>\n"
            << "  cpp_interop_oracle produce <any_out>\n"
            << "  cpp_interop_oracle bench\n";
  return 1;
}
