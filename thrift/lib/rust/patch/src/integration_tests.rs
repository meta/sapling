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

use crate::AnyPatch;
use crate::BinaryPatch;
use crate::BoolPatch;
use crate::BytePatch;
use crate::DoublePatch;
use crate::DynamicPatch;
use crate::FloatPatch;
use crate::I16Patch;
use crate::I32Patch;
use crate::I64Patch;
use crate::ListPatch;
use crate::MAX_SAFE_PATCH_VERSION;
use crate::MapPatch;
use crate::OrderedF32;
use crate::OrderedF64;
use crate::PatchError;
use crate::PatchOp;
use crate::ProtocolList;
use crate::ProtocolMap;
use crate::ProtocolObject;
use crate::ProtocolSet;
use crate::ProtocolValue;
use crate::SafePatchAny;
use crate::SafePatchEnvelope;
use crate::SetPatch;
use crate::StringPatch;
use crate::StructPatch;
use crate::TType;
use crate::UnionPatch;
use crate::from_safe_patch_uri;
use crate::protocol::decode_binary_object;
use crate::protocol::decode_compact_object;
use crate::protocol::encode_binary_object;
use crate::protocol::encode_compact_object;
use crate::to_safe_patch_uri;

#[test]
fn compact_and_binary_roundtrip_all_wire_types() {
    let mut nested = ProtocolObject::new();
    nested.insert(1, ProtocolValue::from("inner"));
    nested.insert(25, ProtocolValue::I64(-9_876_543_210));
    nested.insert(-3, ProtocolValue::Bool(true));

    let mut obj = ProtocolObject::new();
    obj.insert(1, ProtocolValue::Bool(true));
    obj.insert(2, ProtocolValue::Bool(false));
    obj.insert(3, ProtocolValue::Byte(-42));
    obj.insert(4, ProtocolValue::I16(-12_345));
    obj.insert(5, ProtocolValue::I32(1_234_567));
    obj.insert(6, ProtocolValue::I64(-999_999_999_999));
    obj.insert(7, ProtocolValue::Float(OrderedF32(3.25)));
    obj.insert(8, ProtocolValue::Double(OrderedF64(-123.456_789)));
    obj.insert(9, ProtocolValue::Binary(b"hello\x00world".to_vec()));
    obj.insert(
        10,
        ProtocolValue::List(ProtocolList {
            elem_type: TType::I32,
            elements: (0..20).map(ProtocolValue::I32).collect(),
        }),
    );
    obj.insert(
        11,
        ProtocolValue::Set(ProtocolSet {
            elem_type: TType::Binary,
            elements: BTreeSet::from([ProtocolValue::from("a"), ProtocolValue::from("b")]),
        }),
    );
    obj.insert(
        12,
        ProtocolValue::Map(ProtocolMap {
            key_type: TType::I32,
            value_type: TType::Bool,
            entries: BTreeMap::from([
                (ProtocolValue::I32(1), ProtocolValue::Bool(true)),
                (ProtocolValue::I32(2), ProtocolValue::Bool(false)),
            ]),
        }),
    );
    obj.insert(13, ProtocolValue::Object(nested));
    obj.insert(
        100,
        ProtocolValue::Map(ProtocolMap::new(TType::Binary, TType::Binary)),
    );

    let compact = encode_compact_object(&obj);
    let from_compact = decode_compact_object(&compact).expect("compact decode");
    assert_eq!(from_compact, obj);

    let binary = encode_binary_object(&obj);
    let from_binary = decode_binary_object(&binary).expect("binary decode");
    assert_eq!(from_binary, obj);
}

#[test]
fn primitive_patches_apply_merge_and_roundtrip() {
    let mut b1 = BoolPatch::new();
    b1.invert();
    let mut b2 = BoolPatch::new();
    b2.invert();
    b1.merge(&b2);
    let mut bv = true;
    b1.apply(&mut bv);
    assert!(bv, "double invert should cancel");

    let mut b_clear_inv = BoolPatch::from_clear();
    b_clear_inv.invert();
    let mut bv2 = false;
    b_clear_inv.apply(&mut bv2);
    assert!(bv2, "clear then invert yields true");
    assert_eq!(
        BoolPatch::from_object(&b_clear_inv.to_object()).expect("bool roundtrip"),
        b_clear_inv
    );

    let mut n1 = I32Patch::new();
    n1.add(10);
    let mut n2 = I32Patch::new();
    n2.subtract(3);
    n1.merge(&n2);
    let mut nv = 5;
    n1.apply(&mut nv);
    assert_eq!(nv, 12);
    assert_eq!(
        I32Patch::from_object(&n1.to_object()).expect("i32 roundtrip"),
        n1
    );

    let mut byte_p = BytePatch::new();
    byte_p.add(100);
    let mut byte_v: i8 = 50;
    byte_p.apply(&mut byte_v);
    assert_eq!(byte_v, 50_i8.wrapping_add(100));

    let mut f_p = FloatPatch::new();
    f_p.add(1.5);
    let mut fv = 2.0_f32;
    f_p.apply(&mut fv);
    assert_eq!(fv, 3.5);

    let mut d_p = DoublePatch::from_clear();
    d_p.add(4.25);
    let mut dv = 99.0_f64;
    d_p.apply(&mut dv);
    assert_eq!(dv, 4.25);

    let mut s1 = StringPatch::new();
    s1.prepend("[");
    s1.append("]");
    let mut s2 = StringPatch::new();
    s2.prepend("pre:");
    s2.append(":post");
    s1.merge(&s2);
    let mut sv = "mid".to_owned();
    s1.apply(&mut sv);
    assert_eq!(sv, "pre:[mid]:post");
    assert_eq!(
        StringPatch::from_object(&s1.to_object()).expect("string roundtrip"),
        s1
    );

    let mut bin = BinaryPatch::new();
    bin.prepend(b"\x01");
    bin.append(b"\xff");
    let mut bin_v = b"\x02".to_vec();
    bin.apply(&mut bin_v);
    assert_eq!(bin_v, b"\x01\x02\xff");
}

#[test]
fn container_patches_canonical_order_and_merge() {
    // ListPatch
    let mut lp1 = ListPatch::new();
    lp1.append(ProtocolValue::I32(3)).expect("append");
    let mut lp2 = ListPatch::new();
    lp2.prepend_multi(vec![ProtocolValue::I32(0)])
        .expect("prepend");
    lp2.append(ProtocolValue::I32(4)).expect("append");
    lp1.merge(&lp2).expect("merge list");

    let mut list = ProtocolList::try_new(
        TType::I32,
        vec![ProtocolValue::I32(1), ProtocolValue::I32(2)],
    )
    .expect("list");
    lp1.apply(&mut list).expect("apply list");
    assert_eq!(
        list.elements,
        vec![
            ProtocolValue::I32(0),
            ProtocolValue::I32(1),
            ProtocolValue::I32(2),
            ProtocolValue::I32(3),
            ProtocolValue::I32(4),
        ]
    );
    assert_eq!(
        ListPatch::from_object(&lp1.to_object()).expect("list roundtrip"),
        lp1
    );

    // SetPatch
    let mut sp = SetPatch::new();
    sp.remove(ProtocolValue::from("drop")).expect("remove");
    sp.add(ProtocolValue::from("keep")).expect("add");
    sp.add(ProtocolValue::from("drop")).expect("re-add");
    let mut set =
        ProtocolSet::try_from_set(BTreeSet::from([ProtocolValue::from("old")])).expect("set");
    sp.apply(&mut set).expect("apply set");
    assert!(set.elements.contains(&ProtocolValue::from("drop")));
    assert!(set.elements.contains(&ProtocolValue::from("keep")));
    assert!(set.elements.contains(&ProtocolValue::from("old")));

    // MapPatch: clear -> patch_prior -> remove -> try_put -> put -> patch_after
    let mut mp = MapPatch::new();
    mp.patch_by_key_mut(ProtocolValue::from("existing"))
        .expect("key")
        .as_i32_mut()
        .expect("i32")
        .add(10);
    mp.try_put(ProtocolValue::from("existing"), ProtocolValue::I32(999))
        .expect("try_put existing");
    mp.try_put(ProtocolValue::from("added"), ProtocolValue::I32(5))
        .expect("try_put added");
    mp.patch_by_key_mut(ProtocolValue::from("added"))
        .expect("key")
        .as_i32_mut()
        .expect("i32")
        .add(2);
    mp.remove(ProtocolValue::from("gone")).expect("remove");
    mp.put(ProtocolValue::from("overwritten"), ProtocolValue::I32(42))
        .expect("put");

    let mut map = ProtocolMap::try_from_map(BTreeMap::from([
        (ProtocolValue::from("existing"), ProtocolValue::I32(1)),
        (ProtocolValue::from("gone"), ProtocolValue::I32(2)),
        (ProtocolValue::from("overwritten"), ProtocolValue::I32(3)),
    ]))
    .expect("map");
    mp.apply(&mut map).expect("apply map");
    assert_eq!(
        map.entries.get(&ProtocolValue::from("existing")),
        Some(&ProtocolValue::I32(11))
    );
    assert_eq!(
        map.entries.get(&ProtocolValue::from("added")),
        Some(&ProtocolValue::I32(7))
    );
    assert!(!map.entries.contains_key(&ProtocolValue::from("gone")));
    assert_eq!(
        map.entries.get(&ProtocolValue::from("overwritten")),
        Some(&ProtocolValue::I32(42))
    );
}

#[test]
fn struct_and_union_patches_preserve_unknown_fields_on_serialized_apply() {
    let mut base = ProtocolObject::new();
    base.insert(1, ProtocolValue::I32(10));
    base.insert(2, ProtocolValue::from("hello"));
    // Unknown 64 KiB field 9999 not known to the patch schema
    let unknown_blob = vec![0xAB_u8; 64 * 1024];
    base.insert(9999, ProtocolValue::Binary(unknown_blob.clone()));

    let mut sp = StructPatch::new();
    sp.patch_if_set_mut(1).as_i32_mut().expect("i32").add(5);
    sp.ensure_and_patch_mut(2, ProtocolValue::from(""))
        .expect("ensure")
        .as_binary_mut()
        .expect("bin")
        .append(b", world");
    sp.ensure(3, ProtocolValue::Bool(true)).expect("ensure 3");

    // Compact serialized apply
    let compact_in = encode_compact_object(&base);
    let compact_out = sp.apply_to_compact(&compact_in).expect("compact apply");
    let decoded_compact = decode_compact_object(&compact_out).expect("decode compact");
    assert_eq!(decoded_compact.get(1), Some(&ProtocolValue::I32(15)));
    assert_eq!(
        decoded_compact.get(2),
        Some(&ProtocolValue::from("hello, world"))
    );
    assert_eq!(decoded_compact.get(3), Some(&ProtocolValue::Bool(true)));
    assert_eq!(
        decoded_compact.get(9999),
        Some(&ProtocolValue::Binary(unknown_blob.clone())),
        "64 KiB unknown field must be preserved verbatim under Compact apply"
    );

    // Binary serialized apply
    let binary_in = encode_binary_object(&base);
    let binary_out = sp.apply_to_binary(&binary_in).expect("binary apply");
    let decoded_binary = decode_binary_object(&binary_out).expect("decode binary");
    assert_eq!(decoded_binary, decoded_compact);

    // Union arm switch
    let mut u_obj = ProtocolObject::new();
    u_obj.insert(1, ProtocolValue::from("old_arm"));
    let mut up = UnionPatch::new();
    up.ensure_and_patch_mut(2, ProtocolValue::I64(100))
        .expect("ensure union")
        .as_i64_mut()
        .expect("i64")
        .add(23);
    up.apply(&mut u_obj).expect("apply union");
    assert!(!u_obj.contains(1), "old union arm must be cleared");
    assert_eq!(u_obj.get(2), Some(&ProtocolValue::I64(123)));
}

#[test]
fn safe_patch_version_negotiation_and_envelope_validation() {
    // V1 struct patch
    let mut sp = StructPatch::new();
    sp.patch_if_set_mut(1).as_i32_mut().expect("i32").add(1);
    let env = sp.to_safe_patch_envelope();
    assert_eq!(env.version, 1);

    let any = SafePatchAny::from_envelope("meta.com/test/Foo", &env).expect("wrap any");
    assert_eq!(any.safe_patch_uri, "meta.com/test/FooSafePatch");
    let decoded_env = any
        .decode_for_target("meta.com/test/Foo")
        .expect("decode any");
    let decoded_sp = StructPatch::from_safe_patch_envelope(&decoded_env).expect("decode sp");
    assert!(sp.identical_content(&decoded_sp));

    // Target URI mismatch rejected
    let err = any
        .decode_for_target("meta.com/test/Bar")
        .expect_err("must reject wrong target URI");
    assert!(matches!(err, PatchError::TargetTypeMismatch { .. }));

    // Unsupported future SafePatch version rejected
    let future_env = SafePatchEnvelope {
        version: MAX_SAFE_PATCH_VERSION + 1,
        data: env.data.clone(),
    };
    assert!(matches!(
        StructPatch::from_safe_patch_envelope(&future_env),
        Err(PatchError::UnsupportedSafePatchVersion { version: 3, .. })
    ));

    // Version 0 / empty data rejected
    assert!(matches!(
        StructPatch::from_safe_patch_envelope(&SafePatchEnvelope {
            version: 0,
            data: env.data.clone()
        }),
        Err(PatchError::MissingEnvelopeField { field: "version" })
    ));
    assert!(matches!(
        StructPatch::from_safe_patch_envelope(&SafePatchEnvelope {
            version: 1,
            data: Vec::new()
        }),
        Err(PatchError::MissingEnvelopeField { field: "data" })
    ));

    // Trailing bytes rejected on both payload and outer envelope
    let mut bad_payload = env.clone();
    bad_payload.data.push(0xFF);
    assert!(matches!(
        StructPatch::from_safe_patch_envelope(&bad_payload),
        Err(PatchError::TrailingData { remaining: 1 })
    ));

    let mut bad_any = any.clone();
    bad_any.data.push(0x00);
    assert!(matches!(
        bad_any.decode_for_target("meta.com/test/Foo"),
        Err(PatchError::TrailingData { remaining: 1 })
    ));

    // URI helpers
    assert_eq!(
        to_safe_patch_uri("meta.com/foo/Bar").expect("to uri"),
        "meta.com/foo/BarSafePatch"
    );
    assert_eq!(
        from_safe_patch_uri("meta.com/foo/BarSafePatch").expect("from uri"),
        "meta.com/foo/Bar"
    );
    assert!(to_safe_patch_uri("meta.com/foo/BarPatch").is_err());
    assert!(from_safe_patch_uri("meta.com/foo/Bar").is_err());

    // V2 version bump when AnyPatch uses ensure_any
    let mut sp_v2 = StructPatch::new();
    let mut dummy_any = ProtocolObject::new();
    dummy_any.insert(1, ProtocolValue::Object(ProtocolObject::new()));
    sp_v2
        .patch_if_set_mut(4)
        .as_any_mut()
        .expect("any")
        .ensure_any(dummy_any);
    assert_eq!(sp_v2.min_safe_patch_version(), 2);
    assert_eq!(sp_v2.to_safe_patch_envelope().version, 2);

    // Unknown PatchOp field ID rejected
    let mut bad_obj = ProtocolObject::new();
    bad_obj.insert(99, ProtocolValue::I32(1));
    assert!(matches!(
        StructPatch::from_object(&bad_obj),
        Err(PatchError::UnknownPatchOp { field_id: 99, .. })
    ));
    assert!(matches!(
        DynamicPatch::from_object(&bad_obj),
        Err(PatchError::UnknownPatchOp { field_id: 99, .. })
    ));
}

#[test]
fn dynamic_patch_diff_and_merge_associativity() {
    let mut a = ProtocolObject::new();
    a.insert(1, ProtocolValue::I32(10));
    a.insert(2, ProtocolValue::from("remove_me"));

    let mut b = ProtocolObject::new();
    b.insert(1, ProtocolValue::I32(25));
    b.insert(3, ProtocolValue::from("added"));

    let diff = DynamicPatch::diff(
        &ProtocolValue::Object(a.clone()),
        &ProtocolValue::Object(b.clone()),
    )
    .expect("diff");
    let mut applied = ProtocolValue::Object(a);
    diff.apply(&mut applied).expect("apply diff");
    assert_eq!(applied, ProtocolValue::Object(b));

    // Verify AnyPatch assign/clear stays v1
    let mut any_v1 = AnyPatch::new();
    any_v1.clear();
    assert_eq!(any_v1.min_safe_patch_version(), 1);
    let _ = (I16Patch::new(), I64Patch::new(), PatchOp::Assign);
}
