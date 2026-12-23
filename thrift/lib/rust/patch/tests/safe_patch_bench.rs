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
use std::hint::black_box;
use std::time::Instant;

use fbthrift_patch::ProtocolValue;
use fbthrift_patch::protocol::decode_compact_object;
use fbthrift_patch::protocol::encode_compact_object;
use fbthrift_safe_patch_test_included::IncludedNode;
use fbthrift_safe_patch_test_root::Root;
use fbthrift_safe_patch_test_root_patch::RootPatch;

fn bench_ns<F: FnMut()>(iters: usize, mut f: F) -> f64 {
    for _ in 0..(iters / 10).max(10) {
        f();
    }
    let mut samples = Vec::with_capacity(7);
    for _ in 0..7 {
        let start = Instant::now();
        for _ in 0..iters {
            f();
        }
        let elapsed = start.elapsed().as_nanos() as f64 / iters as f64;
        samples.push(elapsed);
    }
    samples.sort_by(|a, b| a.total_cmp(b));
    samples[3]
}

fn main() {
    // 1. One-field builder (vs D123867311 Ligen FFI: 467 ns)
    let one_field_ns = bench_ns(50_000, || {
        let mut p = RootPatch::new();
        p.patch_count().expect("count").add(1);
        black_box(p);
    });

    // 2. 100-op builder (vs D123867311 Ligen FFI: 39.81 us)
    let hundred_ops_ns = bench_ns(5_000, || {
        let mut p = RootPatch::new();
        for _ in 0..100 {
            p.patch_count().expect("count").add(1);
        }
        black_box(p);
    });

    // 3. 1,000-entry map put builder (vs D123999692 CommitStore Ligen FFI: 1.09 ms)
    let keys: Vec<String> = (0..1000).map(|i| format!("entry_{i:04}")).collect();
    let node = IncludedNode {
        value: 42,
        tag: "t".to_owned(),
        ..Default::default()
    };
    let thousand_map_ns = bench_ns(200, || {
        let mut p = RootPatch::new();
        let m = p.patch_nodes().expect("nodes");
        for k in &keys {
            m.put(k, &node).expect("put");
        }
        black_box(p);
    });

    // 4. Decode-once serialized Compact apply (vs D123982911 Ligen FFI: 1.52-1.70 us)
    let mut patch = RootPatch::new();
    patch.patch_count().expect("count").add(5);
    patch.patch_name().expect("name").append("_ok");
    let safe_patch = patch.to_safe_patch();
    let prepared = RootPatch::from_safe_patch(&safe_patch).expect("prepare");

    let base = Root {
        count: 10,
        name: "hello".to_owned(),
        nodes: BTreeMap::from([("a".to_owned(), node.clone())]),
        ..Default::default()
    };
    let compact_small = fbthrift::compact_protocol::serialize_ref(&base);

    let decode_once_small_ns = bench_ns(20_000, || {
        let out = prepared.apply_to_compact(&compact_small).expect("apply");
        black_box(out);
    });

    let static_small_ns = bench_ns(10_000, || {
        let out = RootPatch::apply_safe_patch_to_compact(&safe_patch, &compact_small)
            .expect("static apply");
        black_box(out);
    });

    // 5. Typed in-place apply, to_safe_patch, from_safe_patch
    let typed_apply_in_place_ns = bench_ns(50_000, || {
        let mut target = base.clone();
        prepared
            .apply_in_place(&mut target)
            .expect("apply_in_place");
        black_box(target);
    });
    let mut reuse_target = base.clone();
    let typed_apply_reuse_ns = bench_ns(200_000, || {
        reuse_target.count = 10;
        reuse_target.name.clear();
        reuse_target.name.push_str("hello");
        prepared
            .apply_in_place(&mut reuse_target)
            .expect("apply_in_place");
        black_box(&reuse_target);
    });
    let to_safe_patch_ns = bench_ns(50_000, || {
        let sp = patch.to_safe_patch();
        black_box(sp);
    });
    let from_safe_patch_ns = bench_ns(50_000, || {
        let p = RootPatch::from_safe_patch(&safe_patch).expect("from_safe_patch");
        black_box(p);
    });

    // 6. Decode-once Compact apply with 64 KiB unknown field (vs D123982911 Ligen FFI: 2.01-2.03 us)
    let mut obj_64k = decode_compact_object(&compact_small).expect("decode");
    obj_64k.insert(9999, ProtocolValue::Binary(vec![0xAB_u8; 64 * 1024]));
    let compact_64k = encode_compact_object(&obj_64k);

    let decode_once_64k_ns = bench_ns(5_000, || {
        let out = prepared.apply_to_compact(&compact_64k).expect("apply 64k");
        black_box(out);
    });
    let mut reuse_buf = Vec::with_capacity(compact_64k.len() + 32);
    let decode_once_64k_into_ns = bench_ns(5_000, || {
        prepared
            .apply_to_compact_into(&compact_64k, &mut reuse_buf)
            .expect("apply 64k into");
        black_box(&reuse_buf);
    });
    let decode_once_64k_chunks_ns = bench_ns(50_000, || {
        let out = prepared
            .apply_to_compact_chunks(&compact_64k)
            .expect("apply 64k chunks");
        black_box(out);
    });

    println!("1_field_builder_ns:        {one_field_ns:.1}");
    println!("100_ops_builder_us:        {:.2}", hundred_ops_ns / 1_000.0);
    println!(
        "1000_map_put_builder_us:   {:.2}",
        thousand_map_ns / 1_000.0
    );
    println!("typed_apply_reuse_ns:      {typed_apply_reuse_ns:.1}");
    println!(
        "typed_apply_clone_us:      {:.2}",
        typed_apply_in_place_ns / 1_000.0
    );
    println!("to_safe_patch_ns:          {to_safe_patch_ns:.1}");
    println!("from_safe_patch_ns:        {from_safe_patch_ns:.1}");
    println!(
        "decode_once_compact_us:    {:.2}",
        decode_once_small_ns / 1_000.0
    );
    println!(
        "static_compact_us:         {:.2}",
        static_small_ns / 1_000.0
    );
    println!(
        "decode_once_64k_unk_us:    {:.2}",
        decode_once_64k_ns / 1_000.0
    );
    println!(
        "decode_once_64k_into_us:   {:.2}",
        decode_once_64k_into_ns / 1_000.0
    );
    println!(
        "decode_once_64k_chunks_us: {:.2}",
        decode_once_64k_chunks_ns / 1_000.0
    );
}
