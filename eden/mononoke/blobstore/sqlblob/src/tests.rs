/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeSet;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use anyhow::Context;
use anyhow::Error;
use blobstore::DEFAULT_PUT_BEHAVIOUR;
use borrowed::borrowed;
use bytes::Bytes;
use fbinit::FacebookInit;
use justknobs::test_helpers::JustKnobsInMemory;
use justknobs::test_helpers::KnobVal;
use justknobs::test_helpers::with_just_knobs_async;
use mononoke_macros::mononoke;
use rand::Rng as _;
use rand::RngExt as _;
use rand::distr::Alphanumeric;
use strum::IntoEnumIterator;

use super::*;

async fn test_chunking_methods<Test, Fut>(
    fb: FacebookInit,
    put_behaviour: PutBehaviour,
    do_test: Test,
) -> Result<(), Error>
where
    Test: Fn(CoreContext, CountedSqlblob, Arc<TestSource>) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    for allow_inline in [true, false] {
        let (test_source, config_store) = get_test_config_store();
        let blobstore =
            Sqlblob::with_sqlite_in_memory(put_behaviour, &config_store, allow_inline, 0)?;
        let ctx = CoreContext::test_mock(fb);
        do_test(ctx, blobstore, test_source)
            .await
            .with_context(|| format_err!("while testing allow_inline {allow_inline}"))?;
    }
    Ok(())
}

async fn read_write_size(
    fb: FacebookInit,
    put_behaviour: PutBehaviour,
    blob_size: usize,
) -> Result<(), Error> {
    test_chunking_methods(fb, put_behaviour, |ctx, bs, _| async move {
        borrowed!(ctx);
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key = format!("manifoldblob_test_{suffix}");

        let mut bytes_in = vec![0u8; blob_size];
        rand::rng().fill_bytes(&mut bytes_in);

        let blobstore_bytes = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in));

        assert!(
            !bs.is_present(ctx, &key).await?.assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        // Write a fresh blob
        bs.put(ctx, key.clone(), blobstore_bytes).await?;
        // Read back and verify
        let bytes_out = bs.get(ctx, &key).await?;
        assert_eq!(&bytes_in.to_vec(), bytes_out.unwrap().as_raw_bytes());

        assert!(
            bs.is_present(ctx, &key).await?.assume_not_found_if_unsure(),
            "Blob should exist now"
        );
        Ok(())
    })
    .await
}

#[mononoke::fbinit_test]
async fn read_write(fb: FacebookInit) -> Result<(), Error> {
    for put_behaviour in PutBehaviour::iter() {
        // test a range of sizes that are inlineable and not inlineable
        for size in [0, 1, 2, 3, 64, MAX_INLINE_LEN, 254, 255, 256, 512] {
            let blob_size: usize = size.try_into()?;
            read_write_size(fb, put_behaviour, blob_size)
                .await
                .with_context(|| format_err!("while testing size {size}"))?;
        }
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn double_put(fb: FacebookInit) -> Result<(), Error> {
    test_chunking_methods(fb, DEFAULT_PUT_BEHAVIOUR, |ctx, bs, _| async move {
        borrowed!(ctx);
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key = format!("manifoldblob_test_{suffix}");

        let mut bytes_in = [0u8; 64];
        rand::rng().fill_bytes(&mut bytes_in);

        let blobstore_bytes = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in));

        assert!(
            !bs.is_present(ctx, &key).await?.assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        // Write a fresh blob
        bs.put(ctx, key.clone(), blobstore_bytes.clone()).await?;
        // Write it again
        bs.put(ctx, key.clone(), blobstore_bytes.clone()).await?;

        assert!(
            bs.is_present(ctx, &key).await?.assume_not_found_if_unsure(),
            "Blob should exist now"
        );
        Ok(())
    })
    .await
}

#[mononoke::fbinit_test]
async fn overwrite(fb: FacebookInit) -> Result<(), Error> {
    test_chunking_methods(fb, PutBehaviour::Overwrite, |ctx, bs, _| async move {
        borrowed!(ctx);
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key = format!("manifoldblob_test_{suffix}");

        let mut bytes_1 = [0u8; 64];
        rand::rng().fill_bytes(&mut bytes_1);
        let mut bytes_2 = [0u8; 32];
        rand::rng().fill_bytes(&mut bytes_2);

        let blobstore_bytes_1 = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_1));
        let blobstore_bytes_2 = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_2));

        // Write a fresh blob
        bs.put(ctx, key.clone(), blobstore_bytes_1.clone()).await?;
        // Overwrite it
        bs.put(ctx, key.clone(), blobstore_bytes_2.clone()).await?;

        assert_eq!(
            bs.get(ctx, &key).await?.map(|get| get.into_bytes()),
            Some(blobstore_bytes_2),
        );
        Ok(())
    })
    .await
}

#[mononoke::fbinit_test]
async fn dedup(fb: FacebookInit) -> Result<(), Error> {
    test_chunking_methods(fb, DEFAULT_PUT_BEHAVIOUR, |ctx, bs, _| async move {
        borrowed!(ctx);
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key1 = format!("manifoldblob_test_{suffix}");
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key2 = format!("manifoldblob_test_{suffix}");

        let mut bytes_in = [0u8; 64];
        rand::rng().fill_bytes(&mut bytes_in);

        let blobstore_bytes = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in));

        assert!(
            !bs.is_present(ctx, &key1)
                .await?
                .assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        assert!(
            !bs.is_present(ctx, &key2)
                .await?
                .assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        // Write a fresh blob
        bs.put(ctx, key1.clone(), blobstore_bytes.clone()).await?;
        // Write it again under a different key
        bs.put(ctx, key2.clone(), blobstore_bytes.clone()).await?;

        // Reach inside the store and confirm it only stored the data once
        let data_store = bs.get_data_store();
        let row1 = data_store.get(ctx, &key1).await?.expect("Blob 1 not found");
        let row2 = data_store.get(ctx, &key2).await?.expect("Blob 2 not found");
        assert_eq!(row1.id, row2.id, "Chunk stored under different ids");
        assert_eq!(row1.count, row2.count, "Chunk count differs");
        assert_eq!(
            row1.chunking_method, row2.chunking_method,
            "Chunking method differs"
        );
        Ok(())
    })
    .await
}

#[mononoke::fbinit_test]
async fn link(fb: FacebookInit) -> Result<(), Error> {
    test_chunking_methods(fb, DEFAULT_PUT_BEHAVIOUR, |ctx, bs, _| async move {
        borrowed!(ctx);
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key1 = format!("manifoldblob_test_{suffix}");
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key2 = format!("manifoldblob_test_{suffix}");

        let mut bytes_in = [0u8; 64];
        rand::rng().fill_bytes(&mut bytes_in);

        let blobstore_bytes = BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in));

        assert!(
            !bs.is_present(ctx, &key1)
                .await?
                .assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        assert!(
            !bs.is_present(ctx, &key2)
                .await?
                .assume_not_found_if_unsure(),
            "Blob should not exist yet"
        );

        // Write a fresh blob
        bs.put(ctx, key1.clone(), blobstore_bytes.clone()).await?;
        // Link to a different key
        bs.copy(ctx, &key1, key2.clone()).await?;

        // Check that reads from the two keys match
        let bytes1 = bs.get(ctx, &key1).await?;
        let bytes2 = bs.get(ctx, &key2).await?;
        assert_eq!(
            bytes1.unwrap().as_raw_bytes(),
            bytes2.unwrap().as_raw_bytes()
        );

        // Reach inside the store and confirm it only stored the data once
        let data_store = bs.get_data_store();
        let row1 = data_store.get(ctx, &key1).await?.expect("Blob 1 not found");
        let row2 = data_store.get(ctx, &key2).await?.expect("Blob 2 not found");
        assert_eq!(row1.id, row2.id, "Chunk stored under different ids");
        assert_eq!(row1.count, row2.count, "Chunk count differs");
        assert_eq!(
            row1.chunking_method, row2.chunking_method,
            "Chunking method differs"
        );
        Ok(())
    })
    .await
}

#[mononoke::fbinit_test]
async fn generations(fb: FacebookInit) -> Result<(), Error> {
    for auto_inline_puts in [true, false] {
        // Generate unique keys.
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key1 = format!("manifoldblob_test_{suffix}");
        let suffix: String = rand::rng()
            .sample_iter(&Alphanumeric)
            .take(10)
            .map(char::from)
            .collect();
        let key2 = format!("manifoldblob_test_{suffix}");

        let blobstore_bytes_inline = {
            let mut bytes_in = [0u8; MAX_INLINE_LEN as usize];
            rand::rng().fill_bytes(&mut bytes_in);
            BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in))
        };

        let blobstore_bytes = {
            let mut bytes_in = [0u8; 1024];
            rand::rng().fill_bytes(&mut bytes_in);
            BlobstoreBytes::from_bytes(Bytes::copy_from_slice(&bytes_in))
        };

        for blobstore_bytes in [blobstore_bytes_inline, blobstore_bytes] {
            let (test_source, config_store) = get_test_config_store();
            let bs = Sqlblob::with_sqlite_in_memory(
                DEFAULT_PUT_BEHAVIOUR,
                &config_store,
                auto_inline_puts,
                0, // no grace period for ctime updates,
            )?;
            let ctx = CoreContext::test_mock(fb);
            borrowed!(ctx);

            // Write a fresh blob
            bs.put_with_status(ctx, key1.clone(), blobstore_bytes.clone())
                .await?;

            let generations = bs.get_chunk_generations(ctx, &key1).await?;

            let value_len: u64 = blobstore_bytes.len().try_into()?;
            if !auto_inline_puts || value_len > MAX_INLINE_LEN {
                // Inspect, and determine that the generation number is present
                assert_eq!(
                    generations,
                    vec![Some(2)],
                    "Generation set to 2 {auto_inline_puts} {value_len}"
                );
            } else {
                assert_eq!(
                    generations,
                    [] as [Option<u64>; 0],
                    "No generations expected",
                );
            }

            let mark_gen = set_test_generations(test_source.as_ref(), 4, 3, 0, INITIAL_VERSION + 1);

            config_store.force_update_configs();

            // Set the generation and confirm
            bs.set_generation(ctx, &key1, true, mark_gen).await?;
            let generations = bs.get_chunk_generations(ctx, &key1).await?;
            if value_len > MAX_INLINE_LEN {
                assert_eq!(generations, vec![Some(3)], "Generation set to 3");
            } else {
                // We should now have no generations as the set_generation(key, true) should have inlined
                assert_eq!(
                    generations,
                    [] as [Option<u64>; 0],
                    "No generations expected",
                );
            }

            // don't need to run these with variety of key lengths
            if value_len > MAX_INLINE_LEN {
                // Update via another key, confirm both have put generation
                set_test_generations(test_source.as_ref(), 5, 4, 2, INITIAL_VERSION + 2);
                config_store.force_update_configs();
                bs.put(ctx, key2.clone(), blobstore_bytes.clone()).await?;
                let generations = bs.get_chunk_generations(ctx, &key1).await?;
                assert_eq!(generations, vec![Some(5)], "key1 generation not updated");
                let generations = bs.get_chunk_generations(ctx, &key2).await?;
                assert_eq!(generations, vec![Some(5)], "key2 generation not updated");

                // Now update via the route GC uses, confirm it updates nicely and doesn't leap to
                // the wrong version.
                let mark_gen =
                    set_test_generations(test_source.as_ref(), 999, 10, 3, INITIAL_VERSION + 3);
                config_store.force_update_configs();
                bs.set_generation(ctx, &key1, true, mark_gen).await?;
                let generations = bs.get_chunk_generations(ctx, &key1).await?;
                assert_eq!(generations, vec![Some(10)], "key1 generation not updated");
                let generations = bs.get_chunk_generations(ctx, &key2).await?;
                assert_eq!(generations, vec![Some(10)], "key2 generation not updated");
            }
        }
    }
    Ok(())
}

/// Sum of `value_len` over the generation rows at `generation` on every shard.
async fn generation_value_len(
    ctx: &CoreContext,
    bs: &Sqlblob,
    generation: u64,
) -> Result<u64, Error> {
    let mut total = 0;
    for shard in 0..SQLITE_SHARD_NUM.get() {
        let sizes = bs.get_chunk_sizes_by_generation(ctx, shard).await?;
        total += sizes
            .get(&Some(generation))
            .map_or(0, |(size, _count)| *size);
    }
    Ok(total)
}

/// A value of eight pieces with fixed contents, so the pieces always land on
/// the same shards; they span both of the test's two shards.
fn multi_chunk_value() -> BlobstoreBytes {
    let bytes: Vec<u8> = (0..7 * CHUNK_SIZE + 123).map(|i| (i % 251) as u8).collect();
    BlobstoreBytes::from_bytes(Bytes::from(bytes))
}

#[mononoke::fbinit_test]
async fn generations_multi_chunk(fb: FacebookInit) -> Result<(), Error> {
    let (test_source, config_store) = get_test_config_store();
    let bs = Sqlblob::with_sqlite_in_memory(DEFAULT_PUT_BEHAVIOUR, &config_store, true, 0)?;
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let value = multi_chunk_value();
    let value_len: u64 = value.len().try_into()?;
    let key1 = "generations_multi_chunk_1".to_string();
    let key2 = "generations_multi_chunk_2".to_string();

    bs.put(ctx, key1.clone(), value.clone()).await?;
    assert_eq!(
        bs.get_chunk_generations(ctx, &key1).await?,
        vec![Some(2); 8],
        "every piece's shard should have a row at the put generation, 2"
    );
    assert_eq!(
        generation_value_len(ctx, &bs, 2).await?,
        value_len,
        "the rows' lengths should add up to the value's length once"
    );

    let mark_gen = set_test_generations(test_source.as_ref(), 4, 3, 0, INITIAL_VERSION + 1);
    config_store.force_update_configs();
    bs.set_generation(ctx, &key1, false, mark_gen).await?;
    assert_eq!(
        bs.get_chunk_generations(ctx, &key1).await?,
        vec![Some(3); 8],
        "marking should raise every piece to the mark generation, 3"
    );
    assert_eq!(
        generation_value_len(ctx, &bs, 3).await?,
        value_len,
        "marking should keep the rows' lengths"
    );

    // Writing the same contents under another key refreshes the existing rows,
    // and adds the row missing on a shard, as for a value an older put wrote.
    let chunk_id = bs
        .get_data_store()
        .get(ctx, &key1)
        .await?
        .expect("key1 should exist")
        .id;
    bs.as_inner()
        .chunk_store
        .delete_generation(ctx, &chunk_id, 0)
        .await?;
    assert!(
        bs.get_chunk_generations(ctx, &key1).await?.contains(&None),
        "some pieces should have lost their row"
    );
    set_test_generations(test_source.as_ref(), 5, 4, 2, INITIAL_VERSION + 2);
    config_store.force_update_configs();
    bs.put(ctx, key2.clone(), value).await?;
    assert_eq!(
        bs.get_chunk_generations(ctx, &key2).await?,
        vec![Some(5); 8],
        "a second put should give every piece the new put generation, 5"
    );
    assert_eq!(
        generation_value_len(ctx, &bs, 5).await?,
        value_len,
        "a second put should not inflate the rows' lengths"
    );
    Ok(())
}

/// Number of generation rows at `generation` on every shard.
async fn generation_row_count(
    ctx: &CoreContext,
    bs: &Sqlblob,
    generation: u64,
) -> Result<u64, Error> {
    let mut total = 0;
    for shard in 0..SQLITE_SHARD_NUM.get() {
        let sizes = bs.get_chunk_sizes_by_generation(ctx, shard).await?;
        total += sizes
            .get(&Some(generation))
            .map_or(0, |(_size, count)| *count);
    }
    Ok(total)
}

/// Puts `multi_chunk_value()` under `key` with the per-shard generation rows
/// switch set to `enabled`.
async fn put_with_generation_rows_switch(
    ctx: &CoreContext,
    bs: &Sqlblob,
    key: &str,
    enabled: bool,
) -> Result<(), Error> {
    let knobs = JustKnobsInMemory::new(
        [(
            "scm/mononoke:enable_sqlblob_generation_rows_on_every_shard".to_string(),
            KnobVal::Bool(enabled),
        )]
        .into_iter()
        .collect(),
    );
    with_just_knobs_async(
        knobs,
        Box::pin(bs.put(ctx, key.to_string(), multi_chunk_value())),
    )
    .await
}

#[mononoke::fbinit_test]
async fn generation_rows_switch_off(fb: FacebookInit) -> Result<(), Error> {
    let (test_source, config_store) = get_test_config_store();
    let bs = Sqlblob::with_sqlite_in_memory(DEFAULT_PUT_BEHAVIOUR, &config_store, true, 0)?;
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let value_len: u64 = multi_chunk_value().len().try_into()?;
    let key1 = "generation_rows_switch_off_1";
    let key2 = "generation_rows_switch_off_2";
    let key3 = "generation_rows_switch_off_3";

    // Off is the rule from before every shard got a row: one row, on the last
    // piece's shard, recording the whole value's length.
    put_with_generation_rows_switch(ctx, &bs, key1, false).await?;
    let generations = bs.get_chunk_generations(ctx, key1).await?;
    assert_eq!(
        generation_row_count(ctx, &bs, 2).await?,
        1,
        "with the switch off, the put should insert one row, got {generations:?}"
    );
    assert_eq!(
        generations.last(),
        Some(&Some(2)),
        "the row should be on the last piece's shard, got {generations:?}"
    );
    assert!(
        generations.contains(&None),
        "pieces on the other shard should have no row, got {generations:?}"
    );
    assert_eq!(
        generation_value_len(ctx, &bs, 2).await?,
        value_len,
        "the one row should record the whole value's length"
    );

    // When a piece's row already exists, the put only updates it.
    set_test_generations(test_source.as_ref(), 4, 3, 0, INITIAL_VERSION + 1);
    config_store.force_update_configs();
    put_with_generation_rows_switch(ctx, &bs, key2, false).await?;
    assert_eq!(
        (
            generation_row_count(ctx, &bs, 2).await?,
            generation_row_count(ctx, &bs, 4).await?
        ),
        (0, 1),
        "with the switch off, a second put should move the existing row to the put generation, 4, and insert none"
    );

    // Marking still gives every piece's shard a row, so no piece of a live
    // value can be erased.
    bs.set_generation(ctx, key2, false, 3).await?;
    let generations = bs.get_chunk_generations(ctx, key2).await?;
    assert!(
        generations
            .iter()
            .all(|generation| generation.is_some_and(|g| g >= 3)),
        "after marking at 3, every piece should have a row at 3 or above, got {generations:?}"
    );

    // A row found on a later piece's shard stops the insert an earlier piece
    // needed, whichever piece comes first.
    let chunk_id = bs
        .get_data_store()
        .get(ctx, key2)
        .await?
        .expect("key2 should exist")
        .id;
    bs.as_inner()
        .chunk_store
        .delete_generation(ctx, &chunk_id, 0)
        .await?;
    set_test_generations(test_source.as_ref(), 6, 5, 0, INITIAL_VERSION + 2);
    config_store.force_update_configs();
    put_with_generation_rows_switch(ctx, &bs, key3, false).await?;
    let generations = bs.get_chunk_generations(ctx, key3).await?;
    assert_eq!(
        (
            generations.contains(&None),
            generation_row_count(ctx, &bs, 6).await?
        ),
        (true, 1),
        "with the switch off, a put should only update the remaining row and leave shard 0 without one, got {generations:?}"
    );
    Ok(())
}

#[mononoke::test]
async fn generation_inserts_run_concurrently() -> Result<(), Error> {
    let shard_count = 3 * MAX_CONCURRENT_GENERATION_INSERTS + 1;
    let inserts: BTreeMap<usize, u64> = (0..shard_count).map(|shard_id| (shard_id, 1)).collect();
    let in_flight = AtomicUsize::new(0);
    let max_in_flight = AtomicUsize::new(0);
    let inserted = Mutex::new(BTreeSet::new());
    borrowed!(in_flight, max_in_flight, inserted);

    insert_generations(inserts, |shard_id, _| async move {
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        max_in_flight.fetch_max(now, Ordering::SeqCst);
        // Give the other inserts a chance to start before this one ends.
        tokio::task::yield_now().await;
        in_flight.fetch_sub(1, Ordering::SeqCst);
        inserted.lock().unwrap().insert(shard_id);
        Ok(())
    })
    .await?;

    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        MAX_CONCURRENT_GENERATION_INSERTS,
        "the inserts should run together, up to the limit"
    );
    assert_eq!(
        inserted.lock().unwrap().len(),
        shard_count,
        "every shard should get its row"
    );
    Ok(())
}

#[mononoke::test]
async fn generation_insert_failure_lets_the_others_finish() -> Result<(), Error> {
    let inserts: BTreeMap<usize, u64> = (0..5).map(|shard_id| (shard_id, 1)).collect();
    let inserted = Mutex::new(BTreeSet::new());
    borrowed!(inserted);

    let result = insert_generations(inserts, |shard_id, _| async move {
        if shard_id == 3 {
            bail!("insert on shard {shard_id} failed");
        }
        // Still running when shard 3 fails.
        tokio::task::yield_now().await;
        inserted.lock().unwrap().insert(shard_id);
        Ok(())
    })
    .await;

    assert_eq!(
        result
            .expect_err("one failed insert should fail them all")
            .to_string(),
        "insert on shard 3 failed"
    );
    assert_eq!(
        *inserted.lock().unwrap(),
        BTreeSet::from([0, 1, 2, 4]),
        "the other shards should still get their rows"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn failed_generation_insert_fails_put(fb: FacebookInit) -> Result<(), Error> {
    let (_test_source, config_store) = get_test_config_store();
    // Shard 0 refuses every new generation row.
    let bs = Sqlblob::with_sqlite(
        DEFAULT_PUT_BEHAVIOUR,
        |shard_id| {
            let con = open_sqlite_in_memory()?;
            con.execute_batch(Sqlblob::CREATION_QUERY)?;
            if shard_id == 0 {
                con.execute_batch(
                    "CREATE TRIGGER refuse_generation BEFORE INSERT ON chunk_generation
                     BEGIN SELECT RAISE(ABORT, 'generation insert refused'); END;",
                )?;
            }
            Ok(con)
        },
        &config_store,
        true,
        0,
    )?;
    let ctx = CoreContext::test_mock(fb);
    borrowed!(ctx);

    let key = "failed_generation_insert".to_string();

    let err = bs
        .put(ctx, key.clone(), multi_chunk_value())
        .await
        .expect_err("a refused generation row should fail the put");
    assert!(
        format!("{err:#}").contains("generation insert refused"),
        "the put should fail with the insert's error, got: {err:#}"
    );
    let chunk_key = bs
        .get_data_store()
        .get(ctx, &key)
        .await?
        .expect("the data row should already be written when a generation insert fails")
        .id;
    let expected = format!("generation 2 row for chunk key {chunk_key} on shard 0");
    assert!(
        format!("{err:#}").contains(&expected),
        "the error should name the put generation, 2, the chunk key and the refusing shard, 0, got: {err:#}"
    );
    Ok(())
}

/// Keys listed by walking every shard a page at a time.
struct PrefixListing {
    keys: Vec<String>,
    pages: usize,
    /// Pages with no keys that still had a `resume_after`.
    empty_pages_with_more: usize,
}

async fn list_keys_with_prefix(
    ctx: &CoreContext,
    bs: &CountedSqlblob,
    prefix: &str,
    limit: NonZeroU32,
) -> Result<PrefixListing, Error> {
    let mut listing = PrefixListing {
        keys: Vec::new(),
        pages: 0,
        empty_pages_with_more: 0,
    };
    for shard in 0..bs.shard_count() {
        let mut after = None;
        loop {
            let page = bs
                .get_keys_with_prefix_from_shard(ctx, shard, prefix, after.as_deref(), limit)
                .await?;
            assert!(
                page.keys.len() <= limit.get() as usize,
                "a page must respect the limit"
            );
            listing.pages += 1;
            if page.keys.is_empty() && page.resume_after.is_some() {
                listing.empty_pages_with_more += 1;
            }
            listing.keys.extend(page.keys);
            match page.resume_after {
                Some(resume_after) => after = Some(resume_after),
                None => break,
            }
        }
    }
    listing.keys.sort();
    Ok(listing)
}

#[mononoke::fbinit_test]
async fn test_get_keys_with_prefix_from_shard(fb: FacebookInit) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let (_, config_store) = get_test_config_store();
    let bs = Sqlblob::with_sqlite_in_memory(PutBehaviour::IfAbsent, &config_store, true, 0)?;

    let wanted: Vec<String> = (0..7).map(|i| format!("repo0001.fam_x.{i:02}")).collect();
    // `_`, `%` and `!` in the prefix must match literally, and matching is
    // case-sensitive even where the database's LIKE is not.
    let unwanted = [
        "repo0001.famAx.00",
        "repo0001.fam%x.00",
        "repo0001.fam!x.00",
        "repo0001.fam_y.00",
        "repo0001.fam_x",
        "REPO0001.FAM_X.00",
    ];
    for key in wanted.iter().map(String::as_str).chain(unwanted) {
        bs.put(
            &ctx,
            key.to_string(),
            BlobstoreBytes::from_bytes(Bytes::from_static(b"value")),
        )
        .await?;
    }

    let prefix = "repo0001.fam_x.";
    let limit = NonZeroU32::new(2).expect("2 is non-zero");
    let listing = list_keys_with_prefix(&ctx, &bs, prefix, limit).await?;
    assert_eq!(
        listing.keys, wanted,
        "exactly the keys with the prefix are listed"
    );
    assert!(
        listing.pages > bs.shard_count(),
        "listing should take several pages"
    );

    assert!(
        bs.get_keys_with_prefix_from_shard(&ctx, bs.shard_count(), "repo", None, limit)
            .await
            .is_err(),
        "an out-of-range shard must be rejected"
    );
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_get_keys_with_prefix_from_shard_case_insensitive_like(
    fb: FacebookInit,
) -> Result<(), Error> {
    let ctx = CoreContext::test_mock(fb);
    let (_, config_store) = get_test_config_store();
    // sql_ext makes SQLite's `LIKE` case-sensitive.  Undoing that stands in for
    // a case-insensitive MySQL collation, which returns keys that differ from
    // the prefix only in case.
    let bs = Sqlblob::with_sqlite(
        PutBehaviour::IfAbsent,
        |_| {
            let con = open_sqlite_in_memory()?;
            con.pragma_update(None, "case_sensitive_like", false)?;
            con.execute_batch(Sqlblob::CREATION_QUERY)?;
            Ok(con)
        },
        &config_store,
        true,
        0,
    )?;

    let wanted: Vec<String> = (0..3).map(|i| format!("repo0001.fam_x.{i:02}")).collect();
    let case_variants = ["REPO0001.FAM_X.00", "Repo0001.Fam_X.01"];
    for key in wanted.iter().map(String::as_str).chain(case_variants) {
        bs.put(
            &ctx,
            key.to_string(),
            BlobstoreBytes::from_bytes(Bytes::from_static(b"value")),
        )
        .await?;
    }

    let prefix = "repo0001.fam_x.";
    let limit = NonZeroU32::new(2).expect("2 is non-zero");
    let listing = list_keys_with_prefix(&ctx, &bs, prefix, limit).await?;
    assert_eq!(
        listing.keys, wanted,
        "keys differing only in case are filtered out"
    );

    // Case variants sort first, so with one row per page a shard holding one
    // starts with a page that is empty but resumes.
    let one = NonZeroU32::new(1).expect("1 is non-zero");
    let listing = list_keys_with_prefix(&ctx, &bs, prefix, one).await?;
    assert_eq!(
        listing.keys, wanted,
        "an empty page must not end its shard's listing"
    );
    assert!(
        listing.empty_pages_with_more > 0,
        "a page holding only a case variant should be empty and resume"
    );
    Ok(())
}
