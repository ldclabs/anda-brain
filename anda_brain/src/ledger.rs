//! Memory usage ledger (memory evolution plan, module M1).
//!
//! Off-graph retrieval diagnostics: which graph
//! entities each completed recall surfaced, and which were later corrected
//! (superseded). The ledger — not the graph — absorbs the high-frequency
//! writes. These counters do not reinforce the graph or calibrate utility.
//! Delivery receipts and independently qualified consequence calibration
//! live in `recall_receipt` and `consequence::utility` instead.

use anda_db::{
    collection::{Collection, CollectionConfig},
    database::AndaDB,
    error::DBError,
    query::{Filter, Fv, Query, RangeQuery},
    schema::AndaDBSchema,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

/// Usage counters for one graph entity.
#[derive(Debug, Clone, Default, Serialize, Deserialize, AndaDBSchema)]
pub struct MemoryUsage {
    pub _id: u64,

    /// Graph element id: `C-*` for concepts, `P-*` for propositions (KIP 2.0;
    /// rows still keyed by the 1.x `C:`/`P:` forms are retired on upgrade).
    pub entity: String,

    /// Completed production recalls that surfaced this entity.
    pub recall_count: u64,

    /// Recalls issued by the maintenance self-test (plan module M7). Tracked
    /// separately and never merged into `recall_count`: the brain testing
    /// itself must not count as usage (plan guardrail 1).
    pub self_test_count: u64,

    /// Receipt time of the last diagnostic test, independent of other usage.
    /// Optional: v3 added it, and a schema upgrade may only add optional
    /// fields, so a v2 ledger (Brain 0.12.1) keeps opening.
    #[serde(default)]
    pub last_self_test_at: Option<u64>,

    /// Unix ms of the newest production recall that surfaced this entity.
    pub last_recalled_at: u64,

    /// 1 once the entity has been observed superseded/corrected.
    /// `record_correction` deliberately deduplicates — repeat observations of
    /// the same supersede event must not compound the correction penalty —
    /// so despite the name this is a flag, kept as a count for schema
    /// compatibility.
    pub correction_count: u64,

    /// Unix ms when the newest correction was observed.
    pub last_corrected_at: u64,

    /// Vestigial: the `recall_count` already written back to graph metadata.
    ///
    /// Nothing writes recall counts back any more — reading must not reinforce
    /// what it read (reference Recall policy §1, §32), so the settlement's
    /// reinforcement pass was removed and this ledger became pure
    /// instrumentation. The two fields below survive for stored-record
    /// compatibility; no runtime index or write maintains them.
    pub flushed_recall_count: u64,

    /// Vestigial companion of `flushed_recall_count`; see its docs. (u64
    /// because AndaDB BTree indexes do not support Bool.)
    pub dirty: u64,

    pub updated_at: u64,
}

/// Wrapper around the `memory_usage` collection. All mutations serialize on
/// an internal lock so concurrent recall writebacks cannot race one entity
/// into duplicate rows.
pub struct UsageLedger {
    collection: Arc<Collection>,
    write_lock: tokio::sync::Mutex<()>,
    /// Bounded entity -> document id cache to skip repeated BTree lookups on
    /// hot recall writebacks.
    id_cache: parking_lot::Mutex<HashMap<String, u64>>,
    /// Recalls counted since the last flush.
    pending: parking_lot::Mutex<BTreeMap<String, PendingRecalls>>,
}

/// One entity's recalls waiting to be written.
#[derive(Debug, Clone, Copy, Default)]
struct PendingRecalls {
    count: u64,
    last_at: u64,
}

impl PendingRecalls {
    fn add(&mut self, other: Self) {
        self.count += other.count;
        self.last_at = self.last_at.max(other.last_at);
    }
}

const USAGE_ID_CACHE_MAX: usize = 65_536;

impl UsageLedger {
    pub async fn connect(db: &Arc<AndaDB>) -> Result<Self, DBError> {
        // v3 adds an independent self-test timestamp; legacy counters stay readable.
        let mut schema = MemoryUsage::schema()?;
        schema.with_version(3);
        let collection = db
            .open_or_create_collection(
                schema,
                CollectionConfig {
                    name: "memory_usage".to_string(),
                    description: "Memory usage ledger (recall/correction counters)".to_string(),
                },
                async |collection| {
                    collection.create_btree_index_nx(&["entity"]).await?;
                    collection.remove_btree_index(&["dirty"]).await?;
                    collection
                        .create_btree_index_nx(&["last_recalled_at"])
                        .await?;
                    collection
                        .create_btree_index_nx(&["last_corrected_at"])
                        .await?;
                    Ok(())
                },
            )
            .await?;
        Ok(Self {
            collection,
            write_lock: tokio::sync::Mutex::new(()),
            id_cache: parking_lot::Mutex::new(HashMap::new()),
            pending: Default::default(),
        })
    }

    fn cache_id(&self, entity: &str, id: u64) {
        let mut cache = self.id_cache.lock();
        if cache.len() >= USAGE_ID_CACHE_MAX && !cache.contains_key(entity) {
            cache.clear();
        }
        cache.insert(entity.to_string(), id);
    }

    /// An entity's usage, including recalls not flushed yet.
    pub async fn get(&self, entity: &str) -> Result<Option<MemoryUsage>, DBError> {
        // A flush moves counts from pending into storage. Read both sides
        // under the same lock so the self-test sees each recall exactly once.
        let _guard = self.write_lock.lock().await;
        let pending = self.pending.lock().get(entity).copied();
        let mut row = self.stored(entity).await?;
        if let Some(recalls) = pending {
            let row = row.get_or_insert_with(|| MemoryUsage {
                entity: entity.to_string(),
                ..Default::default()
            });
            row.recall_count += recalls.count;
            row.last_recalled_at = row.last_recalled_at.max(recalls.last_at);
            row.updated_at = row.updated_at.max(recalls.last_at);
        }
        Ok(row)
    }

    async fn stored(&self, entity: &str) -> Result<Option<MemoryUsage>, DBError> {
        let cached = self.id_cache.lock().get(entity).copied();
        if let Some(id) = cached {
            match self.collection.get_as::<MemoryUsage>(id).await {
                Ok(row) if row.entity == entity => return Ok(Some(row)),
                Ok(_) | Err(DBError::NotFound { .. }) => {
                    self.id_cache.lock().remove(entity);
                }
                Err(err) => return Err(err),
            }
        }
        let rows: Vec<MemoryUsage> = self
            .collection
            .search_as(Query {
                search: None,
                filter: Some(Filter::Field((
                    "entity".to_string(),
                    RangeQuery::Eq(Fv::Text(entity.to_string())),
                ))),
                limit: Some(1),
            })
            .await?;
        let row = rows.into_iter().next();
        if let Some(ref found) = row {
            self.cache_id(entity, found._id);
        }
        Ok(row)
    }

    /// Counts one completed recall having surfaced `entities`. Returns how
    /// many were counted.
    ///
    /// The counts wait in memory for [`Self::flush`]: a recall that surfaced a
    /// hundred elements would otherwise make its caller wait for a hundred
    /// row writes. A crash loses at most one flush interval of diagnostics.
    pub fn record_recall(&self, entities: &BTreeSet<String>, now_ms: u64) -> u64 {
        let mut pending = self.pending.lock();
        for entity in entities {
            let recalls = pending.entry(entity.clone()).or_default();
            recalls.count += 1;
            recalls.last_at = recalls.last_at.max(now_ms);
        }
        entities.len() as u64
    }

    /// Writes the counted recalls. What could not be written stays pending.
    pub async fn flush(&self) -> Result<(), DBError> {
        let _guard = self.write_lock.lock().await;
        loop {
            let batch: Vec<(String, PendingRecalls)> = {
                let mut pending = self.pending.lock();
                std::iter::from_fn(|| pending.pop_first()).take(8).collect()
            };
            if batch.is_empty() {
                return Ok(());
            }
            // Drained together: a dropped update poisons the collection.
            let results = futures::future::join_all(
                batch
                    .iter()
                    .map(|(entity, recalls)| self.write_recalls(entity, *recalls)),
            )
            .await;
            let mut failed = None;
            for ((entity, recalls), result) in batch.into_iter().zip(results) {
                if let Err(err) = result {
                    self.pending.lock().entry(entity).or_default().add(recalls);
                    failed = Some(err);
                }
            }
            if let Some(err) = failed {
                return Err(err);
            }
        }
    }

    async fn write_recalls(&self, entity: &str, recalls: PendingRecalls) -> Result<(), DBError> {
        match self.stored(entity).await? {
            Some(row) => {
                self.collection
                    .update(
                        row._id,
                        BTreeMap::from([
                            (
                                "recall_count".to_string(),
                                Fv::U64(row.recall_count + recalls.count),
                            ),
                            (
                                "last_recalled_at".to_string(),
                                Fv::U64(row.last_recalled_at.max(recalls.last_at)),
                            ),
                            (
                                "updated_at".to_string(),
                                Fv::U64(row.updated_at.max(recalls.last_at)),
                            ),
                        ]),
                    )
                    .await?;
            }
            None => {
                let id = self
                    .collection
                    .add_from(&MemoryUsage {
                        entity: entity.to_string(),
                        recall_count: recalls.count,
                        last_recalled_at: recalls.last_at,
                        updated_at: recalls.last_at,
                        ..Default::default()
                    })
                    .await?;
                self.cache_id(entity, id);
            }
        }
        Ok(())
    }

    /// Records a correction (superseded memory) observation. Returns `true`
    /// when this is the first correction seen for the entity, so settlement
    /// can diff "newly corrected since last cycle" out of a full scan.
    pub async fn record_correction(&self, entity: &str, now_ms: u64) -> Result<bool, DBError> {
        let _guard = self.write_lock.lock().await;
        match self.stored(entity).await? {
            Some(row) => {
                if row.correction_count > 0 {
                    return Ok(false);
                }
                self.collection
                    .update(
                        row._id,
                        BTreeMap::from([
                            ("correction_count".to_string(), Fv::U64(1)),
                            ("last_corrected_at".to_string(), Fv::U64(now_ms)),
                            ("updated_at".to_string(), Fv::U64(now_ms)),
                        ]),
                    )
                    .await?;
                Ok(true)
            }
            None => {
                let id = self
                    .collection
                    .add_from(&MemoryUsage {
                        entity: entity.to_string(),
                        correction_count: 1,
                        last_corrected_at: now_ms,
                        updated_at: now_ms,
                        ..Default::default()
                    })
                    .await?;
                self.cache_id(entity, id);
                Ok(true)
            }
        }
    }

    /// Records self-test retrievals (plan M7). Deliberately touches only
    /// `self_test_count` — never `recall_count`/`last_recalled_at` — so the
    /// brain testing itself can never reinforce its own memories
    /// (plan guardrail 1).
    pub async fn record_self_test(
        &self,
        entities: &BTreeSet<String>,
        now_ms: u64,
    ) -> Result<(), DBError> {
        let _guard = self.write_lock.lock().await;
        for entity in entities {
            match self.stored(entity).await? {
                Some(row) => {
                    self.collection
                        .update(
                            row._id,
                            BTreeMap::from([
                                (
                                    "self_test_count".to_string(),
                                    Fv::U64(row.self_test_count + 1),
                                ),
                                ("last_self_test_at".to_string(), Fv::U64(now_ms)),
                                ("updated_at".to_string(), Fv::U64(now_ms)),
                            ]),
                        )
                        .await?;
                }
                None => {
                    let id = self
                        .collection
                        .add_from(&MemoryUsage {
                            entity: entity.clone(),
                            self_test_count: 1,
                            last_self_test_at: Some(now_ms),
                            updated_at: now_ms,
                            ..Default::default()
                        })
                        .await?;
                    self.cache_id(entity, id);
                }
            }
        }
        Ok(())
    }

    /// Rows corrected after `since_ms`, newest signals for scenario mining
    /// (plan M9).
    pub async fn corrected_since(
        &self,
        since_ms: u64,
        limit: usize,
    ) -> Result<Vec<MemoryUsage>, DBError> {
        let rows: Vec<MemoryUsage> = self
            .collection
            .search_as(Query {
                search: None,
                filter: Some(Filter::Field((
                    "last_corrected_at".to_string(),
                    RangeQuery::Gt(Fv::U64(since_ms)),
                ))),
                limit: Some(limit),
            })
            .await?;
        Ok(rows
            .into_iter()
            .filter(|row| row.correction_count > 0)
            .collect())
    }

    /// Removes an entity's ledger row entirely (plan M6 forget cascade).
    pub async fn forget_entity(&self, entity: &str) -> Result<bool, DBError> {
        let _guard = self.write_lock.lock().await;
        let pending = self.pending.lock().remove(entity).is_some();
        match self.stored(entity).await? {
            Some(row) => {
                self.collection.remove(row._id).await?;
                self.id_cache.lock().remove(entity);
                Ok(true)
            }
            None => Ok(pending),
        }
    }
}

/// Negative-knowledge cache (plan M5): remembers probe queries that found
/// nothing, so agents stop paying to hit the same wall. Invalidation is
/// deliberately coarse — any completed formation clears the whole cache
/// (new memory could answer any past miss) — with a TTL as backstop.
///
/// Kept purely in memory: a cache miss only costs one probe query, never
/// correctness, and keeping it off-disk avoids opening/flushing a dedicated
/// AndaDB collection and O(N) row removals on every formation completion.
///
/// Keys are normalized (whitespace-folded, lowercased): the cache exists to
/// absorb repeats, and users re-ask the same question with different casing
/// and spacing.
#[derive(Default)]
pub struct MissCache {
    entries: parking_lot::Mutex<HashMap<String, u64>>,
}

/// Backstop TTL for negative-knowledge entries.
pub const RECALL_MISS_TTL_MS: u64 = 3_600_000;

/// Hard entry cap: unauthenticated probes on public spaces must not be able to
/// grow this cache without bound. At the cap, expired entries are purged; if
/// the cache is still full the new miss simply is not cached (a full cache
/// only costs performance, never correctness).
const MISS_CACHE_MAX_ROWS: usize = 1024;

/// Queries longer than this are never cached (they are unlikely to repeat
/// verbatim, and unbounded query text is a memory amplifier).
const MISS_QUERY_MAX_CHARS: usize = 512;

impl MissCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Cache key: whitespace-folded, lowercased query text.
    fn cache_key(query: &str) -> String {
        let mut out = String::with_capacity(query.len());
        for (i, word) in query.split_whitespace().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            for ch in word.chars() {
                for lower in ch.to_lowercase() {
                    out.push(lower);
                }
            }
        }
        out
    }

    /// True when a fresh (unexpired) miss is cached for this query. Expired
    /// entries are pruned lazily.
    pub fn is_fresh_miss(&self, query: &str, now_ms: u64) -> bool {
        let key = Self::cache_key(query);
        let mut entries = self.entries.lock();
        match entries.get(&key).copied() {
            Some(created_at) if now_ms.saturating_sub(created_at) <= RECALL_MISS_TTL_MS => true,
            Some(_) => {
                entries.remove(&key);
                false
            }
            None => false,
        }
    }

    /// Records a miss observed at `now_ms`. A cache clear racing an in-flight
    /// probe may re-cache a query that just-formed memory can now answer; that
    /// staleness only affects the probe channel and self-heals on the next
    /// formation clear or the TTL.
    pub fn record_miss(&self, query: &str, now_ms: u64) {
        let key = Self::cache_key(query);
        if key.is_empty() || key.chars().count() > MISS_QUERY_MAX_CHARS {
            return;
        }
        let mut entries = self.entries.lock();
        if let Some(created_at) = entries.get_mut(&key) {
            *created_at = now_ms;
            return;
        }
        if entries.len() >= MISS_CACHE_MAX_ROWS {
            entries
                .retain(|_, created_at| now_ms.saturating_sub(*created_at) <= RECALL_MISS_TTL_MS);
            if entries.len() >= MISS_CACHE_MAX_ROWS {
                return;
            }
        }
        entries.insert(key, now_ms);
    }

    /// Drops every cached miss in O(1). Called when formation completes: any
    /// new memory could answer any past miss, and clearing is cheaper than
    /// being wrong.
    pub fn clear(&self) {
        self.entries.lock().clear();
    }
}

/// The ledger as published Brains stored it (0.11 through 0.12.1, schema v2),
/// for upgrade tests.
#[cfg(test)]
pub(crate) mod v2 {
    use super::*;

    #[derive(Debug, Clone, Default, Serialize, Deserialize, AndaDBSchema)]
    pub(crate) struct MemoryUsageV2 {
        pub _id: u64,
        pub entity: String,
        pub recall_count: u64,
        pub self_test_count: u64,
        pub last_recalled_at: u64,
        pub correction_count: u64,
        pub last_corrected_at: u64,
        pub flushed_recall_count: u64,
        pub dirty: u64,
        pub updated_at: u64,
    }

    /// Creates a v2 `memory_usage` collection holding `rows` and flushes it.
    pub(crate) async fn create(db: &AndaDB, rows: &[MemoryUsageV2]) -> Result<(), DBError> {
        let mut schema = MemoryUsageV2::schema()?;
        schema.with_version(2);
        let collection = db
            .open_or_create_collection(
                schema,
                CollectionConfig {
                    name: "memory_usage".to_string(),
                    description: "Memory usage ledger (recall/correction counters)".to_string(),
                },
                async |collection| collection.create_btree_index_nx(&["entity"]).await,
            )
            .await?;
        for row in rows {
            collection.add_from(row).await?;
        }
        collection.flush(anda_engine::unix_ms()).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anda_db::database::DBConfig;

    #[tokio::test]
    async fn a_read_during_flush_sees_each_recall_once() {
        let db = Arc::new(
            AndaDB::create(
                Arc::new(object_store::memory::InMemory::new()),
                DBConfig {
                    name: "ledger_read".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap(),
        );
        let ledger = UsageLedger::connect(&db).await.unwrap();
        let ids = BTreeSet::from(["P-1".to_string()]);
        ledger.record_recall(&ids, 10);
        // Pause a flush after draining the entry but before the row write.
        let guard = ledger.write_lock.lock().await;
        let batch = ledger.pending.lock().remove("P-1").unwrap();
        ledger.record_recall(&ids, 20);
        let read = ledger.get("P-1");
        let (row, ()) = tokio::join!(biased; read, async {
            ledger.write_recalls("P-1", batch).await.unwrap();
            drop(guard);
        });
        let row = row.unwrap().unwrap();
        assert_eq!((row.recall_count, row.last_recalled_at), (2, 20));
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn a_v2_ledger_upgrades_in_place() {
        let store = Arc::new(object_store::memory::InMemory::new());
        let config = DBConfig {
            name: "ledger_upgrade".into(),
            ..Default::default()
        };
        let db = Arc::new(AndaDB::create(store.clone(), config.clone()).await.unwrap());
        v2::create(
            &db,
            &[v2::MemoryUsageV2 {
                entity: "C:7".into(),
                self_test_count: 1,
                updated_at: 1,
                ..Default::default()
            }],
        )
        .await
        .unwrap();
        db.close().await.unwrap();

        let db = Arc::new(AndaDB::open(store, config).await.unwrap());
        let ledger = UsageLedger::connect(&db).await.unwrap();
        let row = ledger.get("C:7").await.unwrap().unwrap();
        assert_eq!(row.self_test_count, 1);
        assert_eq!(row.last_self_test_at, None);
        ledger
            .record_self_test(&BTreeSet::from(["C:7".to_string()]), 42)
            .await
            .unwrap();
        let row = ledger.get("C:7").await.unwrap().unwrap();
        assert_eq!((row.self_test_count, row.last_self_test_at), (2, Some(42)));
        assert!(ledger.forget_entity("C:7").await.unwrap());
        assert!(ledger.get("C:7").await.unwrap().is_none());
        db.close().await.unwrap();
    }

    #[test]
    fn miss_cache_normalizes_expires_caps_and_clears_in_memory() {
        let cache = MissCache::new();
        cache.record_miss("  Hello   WORLD ", 1_000);
        assert!(cache.is_fresh_miss("hello world", 1_000));
        assert!(!cache.is_fresh_miss("hello world", 1_000 + RECALL_MISS_TTL_MS + 1));
        for i in 0..MISS_CACHE_MAX_ROWS + 10 {
            cache.record_miss(&format!("q-{i}"), 2_000);
        }
        assert_eq!(cache.entries.lock().len(), MISS_CACHE_MAX_ROWS);
        cache.clear();
        assert!(!cache.is_fresh_miss("q-0", 2_000));
    }
}
