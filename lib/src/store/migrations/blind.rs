use super::{DATA_BLIND_VERSION, Error, Store, Track, begin};

/// Runs the data migrations that don't require write access. Unlike [`super::write::run`], these
/// are applied in every access mode (blind, read and write).
pub(in super::super) async fn run(store: &Store) -> Result<(), Error> {
    v1::run(store).await?;

    // Ensure we are at the latest version.
    assert_eq!(
        Track::Blind.get(store.acquire_read().await?.db()).await?,
        DATA_BLIND_VERSION
    );

    Ok(())
}

/// Mark leaf nodes as present if their block is stored locally.
///
/// Earlier versions saved leaf nodes received from a peer as missing even if their block was
/// already stored locally. This happened when an updated snapshot reused an unchanged block in a
/// leaf set together with a changed block, so the leaf set got a new parent hash and its unchanged
/// leaves were received again. No block offer was created for them (the block wasn't missing), so
/// they stayed missing forever: the snapshot never became complete, the sync progress never
/// reached 100% and older snapshots were retained as fallback.
mod v1 {
    use super::{super::super::index, *};
    use crate::{
        crypto::Hash,
        protocol::{BlockId, SingleBlockPresence},
    };
    use futures_util::TryStreamExt;
    use sqlx::Row;
    use std::collections::HashSet;

    pub(super) async fn run(store: &Store) -> Result<(), Error> {
        let Some(mut tx) = begin(store, Track::Blind, 1).await? else {
            return Ok(());
        };

        let updates: Vec<(Hash, Hash, BlockId)> = sqlx::query(
            "UPDATE snapshot_leaf_nodes
             SET block_presence = ?
             WHERE block_presence IN (?, ?) AND block_id IN (SELECT id FROM blocks)
             RETURNING parent, locator, block_id",
        )
        .bind(SingleBlockPresence::Present)
        .bind(SingleBlockPresence::Missing)
        .bind(SingleBlockPresence::Expired)
        .fetch(tx.db())
        .map_ok(|row| (row.get(0), row.get(1), row.get(2)))
        .try_collect()
        .await?;

        if updates.is_empty() {
            tx.commit().await?;
            return Ok(());
        }

        tracing::info!(
            count = updates.len(),
            "repaired leaf nodes of stored blocks"
        );

        let parents: Vec<_> = updates
            .iter()
            .map(|(parent, _, _)| *parent)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();

        // Node states depend only on the presence of the nodes, not of the blocks, so they are not
        // affected by this and can be ignored.
        index::update_summaries(tx.db(), &parents).await?;

        let block_id_cache = store.block_id_cache.clone();
        let block_id_cache_updates: Vec<_> = updates
            .into_iter()
            .map(|(_, encoded_locator, block_id)| (encoded_locator, block_id))
            .collect();

        tx.commit_and_then(move || block_id_cache.set_present(&block_id_cache_updates))
            .await?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{super::super::index, *};
    use crate::{
        access_control::WriteSecrets,
        crypto::{Hash, sign::PublicKey},
        db,
        protocol::{
            Block, MultiBlockPresence, RootNodeFilter, SingleBlockPresence, test_utils::Snapshot,
        },
        store::SnapshotWriter,
        version_vector::VersionVector,
    };
    use rand::{RngExt, SeedableRng, rngs::StdRng};
    use sqlx::Row;
    use std::slice;

    // Simulate leaf nodes left missing by earlier versions even though their block is stored, then
    // check the migration repairs them and their ancestors' summaries.
    #[tokio::test]
    async fn v1_repair_missing_leaf_nodes_of_stored_blocks() {
        let mut rng = StdRng::seed_from_u64(0);
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        let (locator_a, block_a): (Hash, Block) = rng.random();
        let (locator_b, block_b): (Hash, Block) = rng.random();
        let snapshot = Snapshot::from_present_blocks([
            (locator_a, block_a.clone()),
            (locator_b, block_b.clone()),
        ]);

        // Receive the nodes but only block `a`. Block `b` is genuinely missing.
        SnapshotWriter::begin(&store, &snapshot)
            .await
            .save_nodes(
                &secrets.write_keys,
                remote_id,
                VersionVector::first(remote_id),
            )
            .await
            .commit()
            .await;

        let mut writer = store.begin_client_write().await.unwrap();
        writer.save_blocks(slice::from_ref(&block_a)).await.unwrap();
        writer.commit().await.unwrap();

        // Put the leaf node of `a` into the state earlier versions left it in: missing although its
        // block is stored, with the summaries reflecting that.
        let mut tx = store.begin_write().await.unwrap();
        let parents: Vec<Hash> = sqlx::query(
            "UPDATE snapshot_leaf_nodes SET block_presence = ? WHERE locator = ? RETURNING parent",
        )
        .bind(SingleBlockPresence::Missing)
        .bind(&locator_a)
        .fetch_all(tx.db())
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
        assert!(!parents.is_empty());
        index::update_summaries(tx.db(), &parents).await.unwrap();
        tx.commit().await.unwrap();

        assert_eq!(
            load_block_presence(&store, &locator_a).await,
            SingleBlockPresence::Missing
        );
        assert_eq!(
            load_root_block_presence(&store, &remote_id).await,
            MultiBlockPresence::None
        );

        run(&store).await.unwrap();

        assert_eq!(
            Track::Blind
                .get(store.acquire_read().await.unwrap().db())
                .await
                .unwrap(),
            DATA_BLIND_VERSION
        );
        assert_eq!(
            load_block_presence(&store, &locator_a).await,
            SingleBlockPresence::Present
        );
        assert_eq!(
            load_block_presence(&store, &locator_b).await,
            SingleBlockPresence::Missing
        );
        assert!(matches!(
            load_root_block_presence(&store, &remote_id).await,
            MultiBlockPresence::Some(_)
        ));

        // Running again is a no-op.
        run(&store).await.unwrap();

        // Once the genuinely missing block is received, the snapshot becomes complete.
        let mut writer = store.begin_client_write().await.unwrap();
        writer.save_blocks(slice::from_ref(&block_b)).await.unwrap();
        writer.commit().await.unwrap();

        assert_eq!(
            load_root_block_presence(&store, &remote_id).await,
            MultiBlockPresence::Full
        );
    }

    async fn load_block_presence(store: &Store, locator: &Hash) -> SingleBlockPresence {
        sqlx::query("SELECT block_presence FROM snapshot_leaf_nodes WHERE locator = ?")
            .bind(locator)
            .fetch_one(store.acquire_read().await.unwrap().db())
            .await
            .unwrap()
            .get(0)
    }

    async fn load_root_block_presence(store: &Store, writer_id: &PublicKey) -> MultiBlockPresence {
        store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node_unpinned(writer_id, RootNodeFilter::Any)
            .await
            .unwrap()
            .summary
            .block_presence
    }
}
