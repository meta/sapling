/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use super::*;

/// A call: its method, the changelist of the source it was made through, if any, and the
/// changelist it was for.
type Call = (&'static str, Option<u64>, u64);

/// Records each describe, print and integrations call with the changelist that
/// `for_change` gave the source it was made through.
struct RecordsTheChange {
    inner: Arc<FakeSource>,
    change: Option<u64>,
    calls: Arc<Mutex<Vec<Call>>>,
}

impl RecordsTheChange {
    fn new(inner: FakeSource) -> Self {
        Self {
            inner: Arc::new(inner),
            change: None,
            calls: Arc::default(),
        }
    }

    /// The changelist `file` is a revision of.
    fn owner(&self, file: &FileRevision) -> u64 {
        self.inner
            .changelists
            .values()
            .find(|changelist| changelist.files.iter().any(|own| key(own) == key(file)))
            .map(|changelist| changelist.number)
            .unwrap_or_else(|| panic!("no changelist has {}", key(file)))
    }

    fn record(&self, call: &'static str, owner: u64) {
        self.calls.lock().unwrap().push((call, self.change, owner));
    }
}

#[async_trait]
impl ChangeSource for RecordsTheChange {
    async fn server_info(&self) -> Result<ServerInfo> {
        self.inner.server_info().await
    }

    async fn latest_change(&self) -> Result<u64> {
        self.inner.latest_change().await
    }

    async fn depots(&self) -> Result<Vec<Depot>> {
        self.inner.depots().await
    }

    async fn submitted_changes(
        &self,
        depot_root: &str,
        after: Option<u64>,
        upto: u64,
        limit: usize,
    ) -> Result<Vec<u64>> {
        self.inner
            .submitted_changes(depot_root, after, upto, limit)
            .await
    }

    async fn describe(&self, change: u64) -> Result<Changelist> {
        self.record("describe", change);
        self.inner.describe(change).await
    }

    async fn print(&self, file: &FileRevision) -> Result<BoxStream<'static, Result<Bytes>>> {
        self.record("print", self.owner(file));
        self.inner.print(file).await
    }

    async fn integrations(
        &self,
        files: &[&FileRevision],
    ) -> Result<HashMap<String, Vec<Integration>>> {
        for file in files {
            self.record("integrations", self.owner(file));
        }
        self.inner.integrations(files).await
    }

    fn for_change(&self, change: u64) -> Option<Self> {
        Some(Self {
            inner: self.inner.clone(),
            change: Some(change),
            calls: self.calls.clone(),
        })
    }
}

#[mononoke::fbinit_test]
async fn test_each_call_for_a_changelist_is_made_through_its_source(
    fb: FacebookInit,
) -> Result<()> {
    let ctx = CoreContext::test_mock(fb);
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let source = RecordsTheChange::new(two_changelists());

    let built = build_changesets(
        &ctx,
        &repo,
        &source,
        DEPOT,
        None,
        &[7, 9],
        &Default::default(),
    )
    .await?;

    assert_eq!(2, built.len());
    let calls = source.calls.lock().unwrap().clone();
    for (call, change, owner) in &calls {
        assert_eq!(Some(*owner), *change, "{call} for {owner}: {calls:?}");
    }
    for expected in [
        ("describe", 7),
        ("describe", 9),
        ("print", 7),
        ("print", 9),
        ("integrations", 9),
    ] {
        assert!(
            calls
                .iter()
                .any(|&(call, _, owner)| (call, owner) == expected),
            "no {expected:?}: {calls:?}"
        );
    }
    Ok(())
}

#[mononoke::fbinit_test]
async fn test_derived_data_rows_name_the_batch(fb: FacebookInit) -> Result<()> {
    let (ctx, dir) = scuba_logging_context(fb)?;
    let repo: TestRepo = test_repo_factory::build_empty(fb).await?;
    let master = BookmarkKey::new("master")?;
    let options = ImportOptions {
        backfill_derivation: BackfillDerivation::OnlySpecificTypes(vec![DerivableType::Fsnodes]),
        ..Default::default()
    };

    import_changelists(
        &ctx,
        &repo,
        &two_changelists(),
        DEPOT,
        &master,
        &[7, 9],
        &options,
    )
    .await?;

    let csids = built_csids(fb, &[7, 9]).await?;
    let rows = scuba_rows(&dir, "Generated derived data batch")?;
    assert!(!rows.is_empty());
    for row in &rows {
        assert_eq!(row["first_change"], 7, "{row:?}");
        assert_eq!(row["last_change"], 9, "{row:?}");
        assert_eq!(row["first_csid"], csids[0], "{row:?}");
        assert_eq!(row["last_csid"], csids[1], "{row:?}");
    }
    let imported = scuba_rows(&dir, "P4 changelist imported")?;
    assert_eq!(imported.len(), 2, "{imported:?}");
    for row in &imported {
        assert!(row.get("first_change").is_none(), "{row:?}");
    }
    Ok(())
}
