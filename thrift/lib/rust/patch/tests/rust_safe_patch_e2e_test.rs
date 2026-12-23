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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::process::Command;

use fbthrift::export::OrderedFloat;
use fbthrift_patch::PatchError;
use fbthrift_patch::ProtocolObject;
use fbthrift_patch::ProtocolValue;
use fbthrift_patch::protocol::decode_compact_object;
use fbthrift_patch::protocol::encode_compact_object;
use fbthrift_safe_patch_test_included::IncludedChoice;
use fbthrift_safe_patch_test_included::IncludedNewType;
use fbthrift_safe_patch_test_included::IncludedNode;
use fbthrift_safe_patch_test_multi::a::MultiA;
use fbthrift_safe_patch_test_multi::b::MultiB;
use fbthrift_safe_patch_test_multi_patch::a::MultiAPatch;
use fbthrift_safe_patch_test_multi_patch::b::MultiBPatch;
use fbthrift_safe_patch_test_root::AssignOnlyPayload;
use fbthrift_safe_patch_test_root::AssignOnlyRoot;
use fbthrift_safe_patch_test_root::LocalNode;
use fbthrift_safe_patch_test_root::Mode;
use fbthrift_safe_patch_test_root::RenamedNode;
use fbthrift_safe_patch_test_root::Root;
use fbthrift_safe_patch_test_root::RootChoice;
use fbthrift_safe_patch_test_root::WrappedId;
use fbthrift_safe_patch_test_root_patch::AssignOnlyRootPatch;
use fbthrift_safe_patch_test_root_patch::RenamedRootPatch;
use fbthrift_safe_patch_test_root_patch::RootChoicePatch;
use fbthrift_safe_patch_test_root_patch::RootPatch;

fn sample_root() -> Root {
    Root {
        enabled: true,
        count: 10,
        name: "core".to_owned(),
        payload: b"bin".to_vec(),
        mode: Mode::OFF,
        values: vec![1, 2],
        labels: BTreeSet::from(["keep".to_owned(), "drop".to_owned()]),
        nodes: BTreeMap::from([
            (
                "k1".to_owned(),
                IncludedNode {
                    value: 5,
                    tag: "t1".to_owned(),
                    ..Default::default()
                },
            ),
            (
                "k_rm".to_owned(),
                IncludedNode {
                    value: 9,
                    tag: "rm".to_owned(),
                    ..Default::default()
                },
            ),
        ]),
        local_node: LocalNode {
            name: "loc".to_owned(),
            weight: 3,
            ..Default::default()
        },
        included_choice: IncludedChoice::text("before".to_owned()),
        float_values: BTreeSet::from([OrderedFloat(1.5_f32)]),
        names_by_score: BTreeMap::from([(OrderedFloat(2.5_f64), "two_half".to_owned())]),
        renamed_node: RenamedNode {
            value: 11,
            ..Default::default()
        },
        boxed_node: Some(Box::new(LocalNode {
            name: "boxed".to_owned(),
            weight: 7,
            ..Default::default()
        })),
        wrapped_id: WrappedId(42),
        assign_only_field: AssignOnlyPayload {
            opaque: "v1".to_owned(),
            version: 1,
            ..Default::default()
        },
        new: "old_new".to_owned(),
        r#return: "old_ret".to_owned(),
        ..Default::default()
    }
}

#[test]
fn generated_rust_safe_patch_facade_covers_all_types_and_features() {
    let mut patch = RootPatch::new();
    patch.patch_enabled().expect("enabled").invert();
    patch.patch_count().expect("count").add(5);
    patch.patch_name().expect("name").prepend("pre_");
    patch.patch_name().expect("name").append("_suf");
    patch.patch_payload().expect("payload").append(b"!");
    patch.patch_mode().expect("mode").assign(Mode::ON);
    patch
        .patch_values()
        .expect("values")
        .append(&3)
        .expect("append");
    patch
        .patch_labels()
        .expect("labels")
        .remove(&"drop".to_owned())
        .expect("remove");
    patch
        .patch_labels()
        .expect("labels")
        .add(&"added".to_owned())
        .expect("add");
    patch
        .patch_nodes()
        .expect("nodes")
        .patch_by_key(&"k1".to_owned())
        .expect("patch k1")
        .patch_value()
        .expect("value")
        .add(50);
    patch
        .patch_nodes()
        .expect("nodes")
        .put(
            &"k2".to_owned(),
            &IncludedNode {
                value: 88,
                tag: "new".to_owned(),
                ..Default::default()
            },
        )
        .expect("put k2");
    patch
        .patch_local_node()
        .expect("local_node")
        .patch_name()
        .expect("local name")
        .append("_patched");
    patch
        .patch_included_choice()
        .expect("included_choice")
        .ensure_number(&777)
        .expect("ensure union arm");
    patch
        .patch_float_values()
        .expect("float_values")
        .add(&OrderedFloat(3.25_f32))
        .expect("add float");
    patch
        .patch_names_by_score()
        .expect("names_by_score")
        .put(&OrderedFloat(9.5_f64), &"nine_half".to_owned())
        .expect("put double key");
    patch
        .patch_renamed_node()
        .expect("renamed_node")
        .patch_value()
        .expect("renamed value")
        .add(9);
    patch
        .patch_boxed_node()
        .expect("boxed_node")
        .patch_weight()
        .expect("boxed weight")
        .add(3);
    patch.patch_wrapped_id().expect("wrapped_id").add(8);
    patch
        .patch_assign_only_field()
        .expect("assign_only_field")
        .assign(&AssignOnlyPayload {
            opaque: "v2".to_owned(),
            version: 2,
            ..Default::default()
        })
        .expect("assign only");
    patch
        .patch_assign_only_map()
        .expect("assign only map")
        .assign(&BTreeMap::from([("k".to_owned(), 77)]))
        .expect("assign only map assign");
    patch.patch_new().expect("keyword new").assign("fresh");
    patch.patch_return().expect("keyword return").append("_ok");

    let base = sample_root();
    let applied = patch.apply(&base).expect("apply");
    let mut applied_in_place = base.clone();
    patch
        .apply_in_place(&mut applied_in_place)
        .expect("apply_in_place");
    assert_eq!(applied_in_place, applied);
    assert!(!applied.enabled);
    assert_eq!(applied.count, 15);
    assert_eq!(applied.name, "pre_core_suf");
    assert_eq!(applied.payload, b"bin!");
    assert_eq!(applied.mode, Mode::ON);
    assert_eq!(applied.values, vec![1, 2, 3]);
    assert_eq!(
        applied.labels,
        BTreeSet::from(["keep".to_owned(), "added".to_owned()])
    );
    assert_eq!(applied.nodes["k1"].value, 55);
    assert_eq!(applied.nodes["k2"].value, 88);
    assert_eq!(applied.local_node.name, "loc_patched");
    assert_eq!(applied.included_choice, IncludedChoice::number(777));
    assert!(applied.float_values.contains(&OrderedFloat(3.25_f32)));
    assert_eq!(applied.names_by_score[&OrderedFloat(9.5_f64)], "nine_half");
    assert_eq!(applied.renamed_node.value, 20);
    assert_eq!(applied.boxed_node.as_ref().expect("boxed").weight, 10);
    assert_eq!(applied.wrapped_id, WrappedId(50));
    assert_eq!(applied.assign_only_field.opaque, "v2");
    assert_eq!(applied.assign_only_map.get("k"), Some(&77));
    assert_eq!(applied.new, "fresh");
    assert_eq!(applied.r#return, "old_ret_ok");

    // Round-trip through generated RootSafePatch struct + Any envelope
    let safe_patch = patch.to_safe_patch();
    assert_eq!(safe_patch.version, 1);
    let roundtripped = RootPatch::from_safe_patch(&safe_patch).expect("from_safe_patch");
    assert!(patch.identical_content(&roundtripped));

    let any = patch.to_safe_patch_any().expect("to_safe_patch_any");
    let from_any = RootPatch::from_safe_patch_any(&any).expect("from_safe_patch_any");
    assert!(patch.identical_content(&from_any));

    // Reject wrong target URI on Any
    let wrong =
        RenamedRootPatch::from_safe_patch_any(&any).expect_err("wrong target URI must be rejected");
    assert!(matches!(wrong, PatchError::TargetTypeMismatch { .. }));

    // Root @patch.AssignOnlyPatch struct
    let mut ao = AssignOnlyRootPatch::new();
    ao.assign(&AssignOnlyRoot {
        content: "replaced".to_owned(),
        ..Default::default()
    })
    .expect("assign only root");
    let ao_out = ao.apply(&AssignOnlyRoot::default()).expect("apply ao");
    assert_eq!(ao_out.content, "replaced");

    // Root union patch
    let mut up = RootChoicePatch::new();
    up.patch_node()
        .expect("union node")
        .patch_value()
        .expect("node val")
        .add(42);
    let u_out = up
        .apply(&RootChoice::text("old".to_owned()))
        .expect("apply union");
    assert_eq!(
        u_out,
        RootChoice::node(IncludedNode {
            value: 42,
            ..Default::default()
        })
    );

    // Multi-file crate facades
    let mut multi_a = MultiAPatch::new();
    multi_a.patch_value().expect("multi a").add(10);
    let ma_base = MultiA {
        value: 5,
        ..Default::default()
    };
    let ma_out = multi_a.apply(&ma_base).expect("apply multi_a");
    assert_eq!(ma_out.value, 15);
    let ma_compact = multi_a
        .apply_to_compact(&fbthrift::compact_protocol::serialize_ref(&ma_base))
        .expect("multi_a compact");
    let ma_decoded: MultiA =
        fbthrift::compact_protocol::deserialize(&ma_compact[..]).expect("decode multi_a");
    assert_eq!(ma_decoded, ma_out);

    let mut multi_b = MultiBPatch::new();
    multi_b
        .patch_nested()
        .expect("multi b")
        .patch_value()
        .expect("nested val")
        .add(20);
    let mb_base = MultiB::text("initial".to_owned());
    let mb_out = multi_b.apply(&mb_base).expect("apply multi_b");
    assert_eq!(
        mb_out,
        MultiB::nested(MultiA {
            value: 20,
            ..Default::default()
        })
    );
    let mb_compact = multi_b
        .apply_to_compact(&fbthrift::compact_protocol::serialize_ref(&mb_base))
        .expect("multi_b compact");
    let mb_decoded: MultiB =
        fbthrift::compact_protocol::deserialize(&mb_compact[..]).expect("decode multi_b");
    assert_eq!(mb_decoded, mb_out);

    // Assign followed by field mutation unpacks assign via ensure_patchable
    let mut assign_then_patch = RootPatch::new();
    assign_then_patch.assign(&base).expect("assign");
    assign_then_patch.patch_count().expect("count").add(3);
    assign_then_patch.patch_name().expect("name").append("_mod");
    let after_assign_patch = assign_then_patch
        .apply(&Root::default())
        .expect("apply assign+patch");
    assert_eq!(after_assign_patch.count, base.count + 3);
    assert_eq!(after_assign_patch.name, format!("{}_mod", base.name));
    let assign_rt = RootPatch::from_safe_patch(&assign_then_patch.to_safe_patch())
        .expect("assign+patch roundtrip");
    assert_eq!(
        assign_rt.apply(&Root::default()).expect("rt apply"),
        after_assign_patch
    );
}

#[test]
fn bidirectional_cpp_dynamic_patch_interop_and_unknown_field_preservation() {
    let oracle = std::env::var("CPP_INTEROP_ORACLE").expect("CPP_INTEROP_ORACLE env var");
    let tmp = std::env::temp_dir().join(format!("thrust_sp_interop_{}", std::process::id()));
    fs::create_dir_all(&tmp).expect("mkdir");

    // ------------------------------------------------------------------
    // Direction 1: Rust fbthrift_patch -> C++ DynamicPatch::fromSafePatch
    // ------------------------------------------------------------------
    let mut rust_patch = RootPatch::new();
    rust_patch.patch_enabled().expect("enabled").invert();
    rust_patch.patch_count().expect("count").add(123);
    rust_patch.patch_name().expect("name").prepend("rs:");
    rust_patch.patch_name().expect("name").append(":end");
    rust_patch
        .patch_values()
        .expect("values")
        .append(&999)
        .expect("append");
    rust_patch
        .patch_labels()
        .expect("labels")
        .remove(&"drop".to_owned())
        .expect("remove");
    rust_patch
        .patch_labels()
        .expect("labels")
        .add(&"from_rust".to_owned())
        .expect("add");
    rust_patch
        .patch_nodes()
        .expect("nodes")
        .patch_by_key(&"k1".to_owned())
        .expect("k1")
        .patch_value()
        .expect("k1.val")
        .add(70);
    rust_patch
        .patch_nodes()
        .expect("nodes")
        .remove(&"k_rm".to_owned())
        .expect("rm k_rm");
    rust_patch
        .patch_local_node()
        .expect("local")
        .patch_name()
        .expect("local.name")
        .append("_rs");
    rust_patch
        .patch_included_choice()
        .expect("choice")
        .ensure_number(&31415)
        .expect("ensure arm");

    let base = sample_root();
    let mut base_obj =
        decode_compact_object(&fbthrift::compact_protocol::serialize_ref(&base)).expect("base obj");
    let unknown_64k = vec![0x5A_u8; 64 * 1024];
    base_obj.insert(7777, ProtocolValue::Binary(unknown_64k.clone()));
    let target_compact = encode_compact_object(&base_obj);

    let rust_any = rust_patch.to_safe_patch_any().expect("rust any");
    let rust_any_bytes = fbthrift::compact_protocol::serialize_ref(&rust_any);

    let any_in_path = tmp.join("rust_any.bin");
    let target_in_path = tmp.join("target.bin");
    let cpp_out_path = tmp.join("cpp_applied.bin");
    fs::write(&any_in_path, &rust_any_bytes).expect("write any");
    fs::write(&target_in_path, &target_compact).expect("write target");

    let status = Command::new(&oracle)
        .args([
            "apply",
            any_in_path.to_str().expect("utf8"),
            target_in_path.to_str().expect("utf8"),
            cpp_out_path.to_str().expect("utf8"),
        ])
        .status()
        .expect("run cpp oracle apply");
    assert!(status.success(), "C++ DynamicPatch::fromSafePatch failed");

    let cpp_applied_bytes = fs::read(&cpp_out_path).expect("read cpp applied");
    let rust_applied_bytes = rust_patch
        .apply_to_compact(&target_compact)
        .expect("rust apply_to_compact");

    let cpp_applied_obj: ProtocolObject =
        decode_compact_object(&cpp_applied_bytes).expect("decode cpp result");
    let rust_applied_obj: ProtocolObject =
        decode_compact_object(&rust_applied_bytes).expect("decode rust result");
    assert_eq!(
        rust_applied_obj, cpp_applied_obj,
        "Rust and C++ DynamicPatch must produce identical objects including 64 KiB unknown field"
    );
    assert_eq!(
        rust_applied_obj.get(7777),
        Some(&ProtocolValue::Binary(unknown_64k.clone()))
    );

    // ------------------------------------------------------------------
    // Direction 2: C++ DynamicPatch::toSafePatch -> Rust RootPatch::from_safe_patch_any
    // ------------------------------------------------------------------
    let cpp_any_path = tmp.join("cpp_any.bin");
    let status2 = Command::new(&oracle)
        .args(["produce", cpp_any_path.to_str().expect("utf8")])
        .status()
        .expect("run cpp oracle produce");
    assert!(status2.success(), "C++ DynamicPatch::toSafePatch failed");

    let cpp_any_bytes = fs::read(&cpp_any_path).expect("read cpp any");
    let cpp_any: thrift_any::Any =
        fbthrift::compact_protocol::deserialize(&cpp_any_bytes[..]).expect("deserialize cpp any");

    let decoded_from_cpp =
        RootPatch::from_safe_patch_any(&cpp_any).expect("Rust must decode C++ SafePatch Any");

    // Apply C++-produced SafePatch in Rust (both typed and serialized with 64 KiB unknown field)
    let rust_typed_from_cpp = decoded_from_cpp.apply(&base).expect("rust typed apply");
    assert!(!rust_typed_from_cpp.enabled);
    assert_eq!(rust_typed_from_cpp.count, 17);
    assert_eq!(rust_typed_from_cpp.name, "[core]");
    assert_eq!(rust_typed_from_cpp.values, vec![1, 2, 99]);
    assert!(rust_typed_from_cpp.labels.contains("from_cpp"));
    assert!(!rust_typed_from_cpp.labels.contains("drop"));
    assert_eq!(rust_typed_from_cpp.nodes["k1"].value, 105);
    assert!(!rust_typed_from_cpp.nodes.contains_key("k_rm"));
    assert_eq!(rust_typed_from_cpp.local_node.name, "loc_cpp");
    assert_eq!(
        rust_typed_from_cpp.included_choice,
        IncludedChoice::number(42)
    );

    // Also cross-verify serialized apply of C++-produced patch against C++ oracle apply!
    let cpp_self_out = tmp.join("cpp_self_applied.bin");
    let status3 = Command::new(&oracle)
        .args([
            "apply",
            cpp_any_path.to_str().expect("utf8"),
            target_in_path.to_str().expect("utf8"),
            cpp_self_out.to_str().expect("utf8"),
        ])
        .status()
        .expect("run cpp self apply");
    assert!(status3.success());
    let cpp_self_obj =
        decode_compact_object(&fs::read(&cpp_self_out).expect("read")).expect("decode cpp self");
    let rust_on_cpp_obj = decode_compact_object(
        &decoded_from_cpp
            .apply_to_compact(&target_compact)
            .expect("rust apply cpp patch"),
    )
    .expect("decode rust on cpp");
    assert_eq!(
        rust_on_cpp_obj, cpp_self_obj,
        "Rust applying C++-produced SafePatch must match C++ DynamicPatch bit-for-bit"
    );
    assert_eq!(
        rust_on_cpp_obj.get(7777),
        Some(&ProtocolValue::Binary(unknown_64k))
    );

    // Verify merge of C++-decoded patch + Rust patch matches sequential apply
    let mut merged = decoded_from_cpp.clone();
    merged.merge(&rust_patch).expect("merge cpp + rust patch");
    let merged_out = merged.apply(&base).expect("apply merged");
    let seq_out = rust_patch
        .apply(&decoded_from_cpp.apply(&base).expect("step 1"))
        .expect("step 2");
    assert_eq!(
        merged_out, seq_out,
        "merged patch must equal sequential apply"
    );

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn safe_patch_edge_case_compatibility_and_associative_merge() {
    use fbthrift_patch::DynamicPatch;
    use fbthrift_patch::ListPatch;
    use fbthrift_patch::MapPatch;
    use fbthrift_patch::PatchOp;
    use fbthrift_patch::ProtocolList;
    use fbthrift_patch::SetPatch;
    use fbthrift_patch::TType;
    use fbthrift_patch::UnionPatch;

    // 1. Struct remove-then-ensure on an already-set optional field overwrites the existing value
    //    in both typed apply AND streaming apply_to_compact.
    let base = sample_root();
    assert!(base.boxed_node.is_some());
    let replacement = Box::new(LocalNode {
        name: "replaced_after_remove".to_owned(),
        weight: 99,
        ..Default::default()
    });
    let mut p = RootPatch::new();
    p.remove_boxed_node().expect("remove boxed_node");
    p.ensure_boxed_node(&replacement)
        .expect("ensure after remove");
    let applied = p.apply(&base).expect("typed apply");
    assert_eq!(applied.boxed_node.as_deref(), Some(replacement.as_ref()));
    let compact_in = fbthrift::compact_protocol::serialize(&base);
    let compact_out = p.apply_to_compact(&compact_in).expect("compact apply");
    let decoded_out: Root =
        fbthrift::compact_protocol::deserialize(&compact_out).expect("deserialize");
    assert_eq!(decoded_out, applied);

    // 2. Wire UnionPatch carrying Remove(1) + ensure(1, 0) matches sequential apply on arm 1 = 42.
    let mut rm_wire = ProtocolObject::new();
    rm_wire.insert(
        PatchOp::Remove as i16,
        ProtocolValue::List(ProtocolList {
            elem_type: TType::I16,
            elements: vec![ProtocolValue::I16(1)],
        }),
    );
    let u_step1 = UnionPatch::from_object(&rm_wire).expect("union remove from wire");
    let mut u_step2 = UnionPatch::new();
    u_step2
        .ensure(1, ProtocolValue::I32(0))
        .expect("ensure arm 1");
    let mut u_merged = u_step1.clone();
    u_merged.merge(&u_step2).expect("merge union remove+ensure");

    let mut target_seq = ProtocolObject::new();
    target_seq.insert(1, ProtocolValue::I32(42));
    let mut target_merged = target_seq.clone();
    u_step1.apply(&mut target_seq).expect("step1");
    u_step2.apply(&mut target_seq).expect("step2");
    u_merged.apply(&mut target_merged).expect("merged");
    assert_eq!(target_merged, target_seq);
    assert_eq!(target_merged.get(1), Some(&ProtocolValue::I32(0)));

    // 3. UnionPatch::remove wire form stays ambiguous in DynamicPatch::from_object and merges cleanly with UnionPatch.
    let mut merged_dyn = DynamicPatch::from_object(&rm_wire).expect("from_object");
    merged_dyn
        .merge(&DynamicPatch::Union(Box::new(u_step2)))
        .expect("merge unknown remove with union patch");
    let mut target_dyn = ProtocolValue::Object({
        let mut o = ProtocolObject::new();
        o.insert(1, ProtocolValue::I32(99));
        o
    });
    merged_dyn.apply(&mut target_dyn).expect("apply dyn");
    let ProtocolValue::Object(res_obj) = target_dyn else {
        panic!("expected object");
    };
    assert_eq!(res_obj.get(1), Some(&ProtocolValue::I32(0)));

    // 4. Transactional failed merges leave the accumulator unchanged for List/Set/Map.
    let mut lp = ListPatch::new();
    lp.append(ProtocolValue::I32(1)).expect("append i32");
    let lp_before = lp.clone();
    let mut bad_lp = ListPatch::new();
    bad_lp
        .prepend_multi(vec![ProtocolValue::Binary(b"x".to_vec())])
        .expect("prep bin");
    bad_lp
        .append(ProtocolValue::Binary(b"y".to_vec()))
        .expect("app bin");
    assert!(lp.merge(&bad_lp).is_err());
    assert_eq!(lp, lp_before);

    let mut sp = SetPatch::new();
    sp.remove(ProtocolValue::I64(5)).expect("rm i64");
    sp.add(ProtocolValue::I32(1)).expect("add i32");
    let sp_before = sp.clone();
    assert!(sp.add(ProtocolValue::I64(5)).is_err());
    assert_eq!(sp, sp_before);

    let mut mp = MapPatch::new();
    mp.put(ProtocolValue::I32(1), ProtocolValue::I32(10))
        .expect("put i32");
    let mp_before = mp.clone();
    assert!(
        mp.put(
            ProtocolValue::I32(1),
            ProtocolValue::Binary(b"bad".to_vec()),
        )
        .is_err()
    );
    assert_eq!(mp, mp_before);

    // 5. Hostile nested list wire payload claiming huge lengths fails cleanly at EOF without OOM.
    let mut hostile = Vec::new();
    for _ in 0..32 {
        hostile.push(0x19); // field delta 1, List
        hostile.push(0xf9); // len >= 15, elem = List
        hostile.push(0x7f); // claims 127 elements
    }
    assert!(decode_compact_object(&hostile).is_err());

    // 6. Zero-copy chunked streaming Compact output matches flat `apply_to_compact` bit-for-bit,
    //    including across removed fields (shifted field-ID deltas) and 64 KiB unknown fields.
    let mut obj_64k =
        decode_compact_object(&fbthrift::compact_protocol::serialize_ref(&base)).expect("decode");
    obj_64k.insert(9999, ProtocolValue::Binary(vec![0xCD_u8; 64 * 1024]));
    let compact_64k = encode_compact_object(&obj_64k);
    let mut chunk_patch = RootPatch::new();
    chunk_patch.remove_boxed_node().expect("remove boxed");
    chunk_patch.patch_count().expect("count").add(7);
    chunk_patch.patch_name().expect("name").append("_chunks");
    let flat_out = chunk_patch
        .apply_to_compact(&compact_64k)
        .expect("flat apply");
    let mut into_out = Vec::new();
    chunk_patch
        .apply_to_compact_into(&compact_64k, &mut into_out)
        .expect("into apply");
    let chunks_out = chunk_patch
        .apply_to_compact_chunks(&compact_64k)
        .expect("chunks apply");
    assert_eq!(into_out, flat_out);
    assert_eq!(chunks_out.to_vec(), flat_out);
    assert_eq!(chunks_out.total_len(), flat_out.len());
    let mut written = Vec::new();
    chunks_out.write_to(&mut written).expect("write_to");
    assert_eq!(written, flat_out);
    // The 64 KiB unknown field must be borrowed directly (owned staging stays tiny).
    assert!(chunks_out.chunk_count() >= 2);
}

#[test]
fn typed_thrift_any_pack_unpack_and_static_any_patch_helpers() {
    use fbthrift_patch::PatchError;
    use fbthrift_safe_patch::any_uri;
    use fbthrift_safe_patch::is_any_type;
    use fbthrift_safe_patch::pack_any;
    use fbthrift_safe_patch::pack_any_binary;
    use fbthrift_safe_patch::pack_union_any;
    use fbthrift_safe_patch::static_patch::StaticAnyPatch;
    use fbthrift_safe_patch::try_unpack_any;
    use fbthrift_safe_patch::unpack_any;

    let root = sample_root();
    let packed_compact = pack_any(&root).expect("pack compact");
    let packed_binary = pack_any_binary(&root).expect("pack binary");

    assert!(is_any_type::<Root>(&packed_compact));
    assert!(!is_any_type::<IncludedNode>(&packed_compact));
    assert_eq!(
        any_uri(&packed_compact),
        Some(<Root as fbthrift::GetUri>::uri())
    );
    assert_eq!(
        unpack_any::<Root>(&packed_compact).expect("unpack compact"),
        root
    );
    assert_eq!(
        unpack_any::<Root>(&packed_binary).expect("unpack binary"),
        root
    );
    assert_eq!(
        try_unpack_any::<IncludedNode>(&packed_compact).expect("try mismatch"),
        None
    );
    assert!(matches!(
        unpack_any::<IncludedNode>(&packed_compact),
        Err(PatchError::TargetTypeMismatch { .. })
    ));

    // Union pack/unpack round-trip.
    let choice = IncludedChoice::number(42);
    let packed_union = pack_union_any(&choice).expect("pack union");
    assert!(is_any_type::<IncludedChoice>(&packed_union));
    assert_eq!(
        unpack_any::<IncludedChoice>(&packed_union).expect("unpack union"),
        choice
    );

    // Typed SafePatch v2 `StaticAnyPatch`: ensure_typed + patch_if_type_is<Root, RootPatch>.
    let mut sub = RootPatch::new();
    sub.patch_count().expect("count").add(10);
    sub.patch_name().expect("name").append("_any");

    let mut any_patch = StaticAnyPatch::new();
    any_patch
        .ensure_typed(&Root {
            count: 5,
            name: "init".to_owned(),
            ..Default::default()
        })
        .expect("ensure_typed");
    any_patch
        .patch_if_type_is::<Root, RootPatch>(&sub)
        .expect("patch_if_type_is");

    // 1) Applied to an existing Compact Root Any: preserves existing fields and applies sub-patch.
    let patched_existing = any_patch
        .apply_copy(&packed_compact)
        .expect("apply existing");
    let unpacked_existing = unpack_any::<Root>(&patched_existing).expect("unpack existing");
    assert_eq!(unpacked_existing.count, root.count + 10);
    assert_eq!(unpacked_existing.name, format!("{}_any", root.name));

    // 2) Applied to a Binary-encoded Root Any: transparently decodes/patches/re-encodes Binary.
    let patched_binary = any_patch.apply_copy(&packed_binary).expect("apply binary");
    let unpacked_binary = unpack_any::<Root>(&patched_binary).expect("unpack binary");
    assert_eq!(unpacked_binary, unpacked_existing);

    // 3) Applied to a different-type Any (IncludedChoice): switches to ensured Root default then applies sub-patch.
    let patched_switched = any_patch.apply_copy(&packed_union).expect("apply switched");
    let unpacked_switched = unpack_any::<Root>(&patched_switched).expect("unpack switched");
    assert_eq!(unpacked_switched.count, 15);
    assert_eq!(unpacked_switched.name, "init_any");

    // 4) assign_typed overwrites any target cleanly (v1).
    let mut assign_patch = StaticAnyPatch::new();
    assign_patch.assign_typed(&root).expect("assign_typed");
    let assigned_out = assign_patch
        .apply_copy(&packed_union)
        .expect("apply assign");
    assert_eq!(
        unpack_any::<Root>(&assigned_out).expect("unpack assigned"),
        root
    );
}

#[test]
fn test_merge_associativity_and_clear_ensure_parity_with_cpp() {
    let mut p1 = RootPatch::new();
    p1.patch_count().expect("count").add(10);
    p1.patch_name().expect("name").prepend("pre_");
    p1.patch_values()
        .expect("values")
        .append(&100)
        .expect("append");
    p1.patch_included_choice()
        .expect("choice")
        .ensure_number(&77)
        .expect("ensure_number");

    let mut p2 = RootPatch::new();
    p2.patch_count().expect("count").add(-3);
    p2.patch_name().expect("name").append("_mid");
    p2.patch_labels()
        .expect("labels")
        .remove(&"keep".to_owned())
        .expect("remove");
    p2.patch_labels()
        .expect("labels")
        .add(&"added".to_owned())
        .expect("add");

    let mut p3 = RootPatch::new();
    p3.patch_count().expect("count").add(5);
    p3.patch_name().expect("name").append("_end");
    p3.patch_included_choice()
        .expect("choice")
        .patch_number()
        .expect("patch_number")
        .add(23);

    // (p1 merge p2) merge p3
    let mut left = p1.clone();
    left.merge(&p2).expect("left merge p2");
    left.merge(&p3).expect("left merge p3");

    // p1 merge (p2 merge p3)
    let mut p23 = p2.clone();
    p23.merge(&p3).expect("p2 merge p3");
    let mut right = p1.clone();
    right.merge(&p23).expect("right merge p23");

    // Sequential application reference
    let base = sample_root();
    let seq = p3
        .apply(&p2.apply(&p1.apply(&base).expect("p1")).expect("p2"))
        .expect("p3");

    let out_left = left.apply(&base).expect("left apply");
    let out_right = right.apply(&base).expect("right apply");
    assert_eq!(out_left, seq);
    assert_eq!(out_right, seq);

    // Verify streaming Compact + zero-copy chunks + C++ DynamicPatch oracle all match identically.
    let base_compact = fbthrift::compact_protocol::serialize_ref(&base);
    let compact_left = left.apply_to_compact(&base_compact).expect("compact left");
    let chunks_left = left
        .apply_to_compact_chunks(&base_compact)
        .expect("chunks left")
        .to_vec();
    assert_eq!(compact_left, chunks_left);
    let decoded_compact: Root =
        fbthrift::compact_protocol::deserialize(&compact_left[..]).expect("decode compact");
    assert_eq!(decoded_compact, seq);

    // Cross-check composed Rust SafePatch through C++ DynamicPatch oracle.
    let any_bytes = fbthrift::compact_protocol::serialize_ref(
        &left.to_safe_patch_any().expect("to_safe_patch_any"),
    );
    let tmp = std::env::temp_dir().join(format!("sp_assoc_{}", std::process::id()));
    fs::create_dir_all(&tmp).expect("mkdir");
    let any_path = tmp.join("patch.any");
    let tgt_path = tmp.join("target.bin");
    let out_path = tmp.join("out.bin");
    fs::write(&any_path, &any_bytes).expect("write any");
    fs::write(&tgt_path, &base_compact).expect("write target");
    let oracle = std::env::var("CPP_INTEROP_ORACLE").expect("CPP_INTEROP_ORACLE env");
    let status = Command::new(&oracle)
        .args([
            "apply",
            any_path.to_str().expect("any path"),
            tgt_path.to_str().expect("tgt path"),
            out_path.to_str().expect("out path"),
        ])
        .status()
        .expect("run cpp_interop_oracle");
    assert!(status.success(), "cpp_interop_oracle apply failed");
    let cpp_bytes = fs::read(&out_path).expect("read cpp out");
    let _ = fs::remove_dir_all(&tmp);
    let cpp_decoded: Root =
        fbthrift::compact_protocol::deserialize(&cpp_bytes[..]).expect("decode cpp out");
    assert_eq!(cpp_decoded, seq);
}

#[test]
fn test_binary_protocol_unknown_fields_and_version_rejection() {
    use fbthrift_patch::protocol::decode_binary_object;
    use fbthrift_patch::protocol::encode_binary_object;

    let base = sample_root();
    let base_bin = fbthrift::binary_protocol::serialize(&base);
    let mut obj = decode_binary_object(&base_bin).expect("decode binary");
    obj.insert(9999, ProtocolValue::Binary(b"unknown_binary_blob".to_vec()));
    let bin_with_unknown = encode_binary_object(&obj);

    let mut patch = RootPatch::new();
    patch.patch_count().expect("count").add(12);
    let patched_bin = patch
        .apply_to_binary(&bin_with_unknown)
        .expect("apply_to_binary");
    let patched_obj = decode_binary_object(&patched_bin).expect("decode patched binary");
    assert_eq!(
        patched_obj.get(9999),
        Some(&ProtocolValue::Binary(b"unknown_binary_blob".to_vec())),
        "Binary protocol patch must preserve unknown fields verbatim"
    );
    let decoded: Root =
        fbthrift::binary_protocol::deserialize(&patched_bin[..]).expect("deserialize binary");
    assert_eq!(decoded.count, base.count + 12);

    let mut bad_sp = patch.to_safe_patch();
    bad_sp.version = 0;
    assert!(matches!(
        RootPatch::from_safe_patch(&bad_sp),
        Err(PatchError::UnsupportedSafePatchVersion { version: 0, .. })
    ));
    bad_sp.version = 99;
    assert!(matches!(
        RootPatch::from_safe_patch(&bad_sp),
        Err(PatchError::UnsupportedSafePatchVersion { version: 99, .. })
    ));
    let mut trailing = patch.to_safe_patch();
    trailing.data.push(0xFF);
    assert!(matches!(
        RootPatch::from_safe_patch(&trailing),
        Err(PatchError::TrailingData { remaining: 1 })
    ));
}

#[test]
fn test_clear_then_patch_terse_and_included_newtype_parity_with_cpp() {
    let base = sample_root();
    let base_compact = fbthrift::compact_protocol::serialize_ref(&base);

    // 1. Clear followed by unqualified, terse, and cross-file @rust.NewType field patches.
    let mut p = RootPatch::new();
    p.clear();
    p.patch_count().expect("count").add(9);
    p.patch_terse_count().expect("terse").add(5);
    p.patch_included_new_type().expect("included nt").add(11);

    let in_place = p.apply(&base).expect("apply_in_place");
    assert_eq!(in_place.count, 9);
    assert_eq!(in_place.terse_count, 5);
    assert_eq!(in_place.included_new_type, IncludedNewType(11));

    let compact_out = p.apply_to_compact(&base_compact).expect("apply_to_compact");
    let chunks_out = p
        .apply_to_compact_chunks(&base_compact)
        .expect("apply_to_compact_chunks")
        .to_vec();
    assert_eq!(compact_out, chunks_out);
    let decoded_compact: Root =
        fbthrift::compact_protocol::deserialize(&compact_out[..]).expect("decode compact");
    assert_eq!(decoded_compact, in_place);

    // Cross-check against C++ DynamicPatch oracle.
    let oracle = std::env::var("CPP_INTEROP_ORACLE").expect("CPP_INTEROP_ORACLE env");
    let tmp = std::env::temp_dir().join(format!("sp_clear_terse_{}", std::process::id()));
    fs::create_dir_all(&tmp).expect("mkdir");
    let any_path = tmp.join("clear.any");
    let tgt_path = tmp.join("target.bin");
    let out_path = tmp.join("out.bin");
    let any_bytes = fbthrift::compact_protocol::serialize_ref(
        &p.to_safe_patch_any().expect("to_safe_patch_any"),
    );
    fs::write(&any_path, &any_bytes).expect("write any");
    fs::write(&tgt_path, &base_compact).expect("write target");
    let status = Command::new(&oracle)
        .args([
            "apply",
            any_path.to_str().expect("any"),
            tgt_path.to_str().expect("tgt"),
            out_path.to_str().expect("out"),
        ])
        .status()
        .expect("run oracle");
    assert!(status.success(), "cpp_interop_oracle apply failed");
    let cpp_bytes = fs::read(&out_path).expect("read cpp out");
    let cpp_decoded: Root =
        fbthrift::compact_protocol::deserialize(&cpp_bytes[..]).expect("decode cpp");
    assert_eq!(cpp_decoded, in_place);

    // 2. Patching a terse field starting from its intrinsic default (0, omitted on Compact wire)
    // without `clear()` must agree across in-place, Compact streaming, and C++ DynamicPatch.
    let mut pt = RootPatch::new();
    pt.patch_terse_count().expect("terse").add(7);
    let t_in_place = pt.apply(&base).expect("terse in_place");
    assert_eq!(t_in_place.terse_count, 7);
    let t_compact = pt.apply_to_compact(&base_compact).expect("terse compact");
    let t_decoded: Root =
        fbthrift::compact_protocol::deserialize(&t_compact[..]).expect("decode terse compact");
    assert_eq!(t_decoded, t_in_place);

    let any_t_path = tmp.join("terse.any");
    let out_t_path = tmp.join("terse_out.bin");
    let any_t_bytes = fbthrift::compact_protocol::serialize_ref(
        &pt.to_safe_patch_any().expect("to_safe_patch_any terse"),
    );
    fs::write(&any_t_path, &any_t_bytes).expect("write terse any");
    let status_t = Command::new(&oracle)
        .args([
            "apply",
            any_t_path.to_str().expect("any_t"),
            tgt_path.to_str().expect("tgt"),
            out_t_path.to_str().expect("out_t"),
        ])
        .status()
        .expect("run oracle terse");
    assert!(status_t.success(), "cpp_interop_oracle terse apply failed");
    let cpp_t_bytes = fs::read(&out_t_path).expect("read cpp terse out");
    let _ = fs::remove_dir_all(&tmp);
    let cpp_t_decoded: Root =
        fbthrift::compact_protocol::deserialize(&cpp_t_bytes[..]).expect("decode cpp terse");
    assert_eq!(cpp_t_decoded, t_in_place);
}
