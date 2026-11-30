/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use mononoke_macros::mononoke;
use thrift_convert::DeserializeError;
use thrift_convert::ThriftConvert;
use thrift_convert_test as thrift;

#[derive(ThriftConvert, Debug, Eq, PartialEq, Clone)]
#[thrift(thrift::ThriftStruct)]
struct TestStruct {
    a: u32,
    b: String,
    c: i64,
    d: Vec<i32>,
    e: SubTestStruct,
    f: Vec<SubTestStruct>,
}

#[derive(ThriftConvert, Debug, Eq, PartialEq, Clone)]
#[thrift(thrift::ThriftSecondStruct)]
struct SubTestStruct {
    x: u64,
    y: String,
    z: Option<String>,
}

#[derive(ThriftConvert, Debug, Eq, PartialEq, Clone)]
#[thrift(thrift::ThriftUnion)]
enum TestEnum {
    #[thrift(thrift::ThriftEmpty)]
    First,
    Second(TestStruct),
    Third(SubTestStruct),
}

fn round_trips(s: impl ThriftConvert + std::fmt::Debug + Clone + Eq) {
    let thrift = s.clone().into_thrift();
    let round_triped = ThriftConvert::from_thrift(thrift).unwrap();
    assert_eq!(s, round_triped);
}

#[mononoke::test]
fn test_derive_thrift_convert() {
    let test = TestStruct {
        a: 1,
        b: "hello".to_string(),
        c: -2,
        d: vec![10, 20, 30],
        e: SubTestStruct {
            x: 3,
            y: "olleh".to_string(),
            z: None,
        },
        f: vec![
            SubTestStruct {
                x: 1,
                y: "world".to_string(),
                z: None,
            },
            SubTestStruct {
                x: 2,
                y: "dlrow".to_string(),
                z: Some("goodbye".to_string()),
            },
        ],
    };

    let test_enum_first = TestEnum::First;
    round_trips(test_enum_first);

    let test_enum_second = TestEnum::Second(test.clone());
    round_trips(test_enum_second);

    let test_enum_third = TestEnum::Third(test.e.clone());
    round_trips(test_enum_third);

    round_trips(test);
}

#[mononoke::test]
fn test_bytes_that_do_not_decode_are_typed() {
    let not_thrift = bytes::Bytes::from_static(b"garbage");
    let err = TestStruct::from_bytes(&not_thrift).expect_err("garbage does not decode");
    assert!(
        err.downcast_ref::<DeserializeError>().is_some(),
        "a compact protocol error is typed: {err:#}"
    );

    // Valid Thrift that names no variant of the union.
    let no_variant = fbthrift::compact_protocol::serialize(thrift::ThriftUnion::default());
    let err = TestEnum::from_bytes(&no_variant).expect_err("no variant does not convert");
    assert!(
        err.downcast_ref::<DeserializeError>().is_some(),
        "a conversion error is typed: {err:#}"
    );
}
