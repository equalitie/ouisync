use tracing::instrument;

use super::{
    Error, block,
    block_expiration_tracker::BlockExpirationTracker,
    block_id_cache::BlockIdCache,
    block_ids, index, inner_node, leaf_node,
    quota::{self, QuotaError},
    root_node::{self, RootNodeStatus},
};
use crate::{
    StorageSize,
    block_tracker::BlockOfferState,
    crypto::{CacheHash, Hash, Hashable, sign::PublicKey},
    db::{self, TransactionId},
    future::TryStreamExt as _,
    protocol::{
        Block, BlockId, InnerNodes, LeafNodes, MultiBlockPresence, NodeState, Proof,
        RootNodeFilter, SingleBlockPresence, Summary,
    },
    repository,
    store::block::BlockWriter,
};
use std::{
    collections::{HashMap, HashSet},
    mem, slice,
    sync::Arc,
};

/// Store operations for the client side of the sync protocol.
pub(crate) struct ClientWriter {
    db: db::WriteTransaction,
    block_expiration_tracker: Option<Arc<BlockExpirationTracker>>,
    quota: Option<StorageSize>,
    summary_updates: Vec<Hash>,
    // Branches whose received root nodes inherited their final state (approved or rejected) from
    // existing nodes with the same hash and so won't be picked up by `finalize_snapshots`.
    approved_branches: Vec<PublicKey>,
    rejected_branches: Vec<PublicKey>,
    new_blocks: Vec<BlockId>,
    block_id_cache: BlockIdCache,
    block_id_cache_updates: Vec<(Hash, BlockId)>,
}

impl ClientWriter {
    pub(super) async fn begin(
        mut db: db::WriteTransaction,
        block_id_cache: BlockIdCache,
        block_expiration_tracker: Option<Arc<BlockExpirationTracker>>,
    ) -> Result<Self, Error> {
        let quota = repository::quota::get(&mut db).await?;

        Ok(Self {
            db,
            block_expiration_tracker,
            quota,
            summary_updates: Vec::new(),
            approved_branches: Vec::new(),
            rejected_branches: Vec::new(),
            new_blocks: Vec::new(),
            block_id_cache,
            block_id_cache_updates: Vec::new(),
        })
    }

    pub fn as_reader_mut(&mut self) -> ClientReaderMut<'_> {
        ClientReaderMut {
            db: &mut self.db,
            quota: &self.quota,
        }
    }

    /// Returns those of the given node hashes whose child nodes are not in the store.
    pub async fn filter_nodes_without_children(
        &mut self,
        hashes: &[Hash],
    ) -> Result<HashSet<Hash>, Error> {
        index::filter_nodes_without_children(&mut self.db, hashes).await
    }

    /// Saves received root node into the store.
    pub async fn save_root_node(
        &mut self,
        proof: Proof,
        block_presence: &MultiBlockPresence,
    ) -> Result<RootNodeStatus, Error> {
        let status = root_node::status(&mut self.db, &proof, block_presence).await?;

        if status.write() {
            let (node, _) = root_node::create(
                &mut self.db,
                proof,
                Summary::INCOMPLETE,
                RootNodeFilter::Published,
            )
            .await?;

            // If a node with the same hash already exists, the new node inherits its state. If
            // that state is final, the node won't be finalized again and so we need to report its
            // branch as approved/rejected here, otherwise the branch change would go unnoticed.
            match node.summary.state {
                NodeState::Approved => self.approved_branches.push(node.proof.writer_id),
                NodeState::Rejected => self.rejected_branches.push(node.proof.writer_id),
                NodeState::Incomplete | NodeState::Complete => (),
            }

            self.summary_updates.push(node.proof.hash);
        }

        Ok(status)
    }

    // Precondition: `node_sets` must be topologically sorted, that is, for any two node sets `M`,
    // `N` from `node_sets` if the parent hash of `M` is present in `N`, then `N` must be sorted
    // before `M`.
    //
    // Returns a map where each entry corresponds to one set from `node_sets` where the key is the
    // parent hash of the node set and value is a vec of statuses, one for each non-orphan,
    // non-empty node of the node set.
    pub async fn save_inner_nodes(
        &mut self,
        node_sets: &[CacheHash<InnerNodes>],
    ) -> Result<HashMap<Hash, Vec<InnerNodeStatus>>, Error> {
        // TODO: assert the precondition holds (consider using `debug_assert`).

        // Hashes that correspond either to nodes that are already stored or to nodes from
        // `node_sets` whose parent hashes are valid. Used later to filter out orphaned nodes.
        // TODO: optimize this to use only one db query
        let mut valid_hashes = HashSet::new();
        for nodes in node_sets {
            let parent_hash = nodes.hash();

            if valid_hashes.contains(&parent_hash) {
                valid_hashes.extend(nodes.iter().map(|(_, node)| node.hash));
            } else if index::parent_exists(&mut self.db, &parent_hash).await? {
                valid_hashes.insert(parent_hash);
                valid_hashes.extend(nodes.iter().map(|(_, node)| node.hash));
            } else {
                tracing::warn!("parent node not found: {parent_hash:?}");
            }
        }

        // Load existing nodes with the same hashes
        let hashes: Vec<_> = node_sets
            .iter()
            .flat_map(|nodes| nodes.iter().map(|(_, node)| node.hash))
            .collect();
        let local_nodes = inner_node::load(&mut self.db, &hashes).await?;

        // Compute statuses
        let status_sets = node_sets
            .iter()
            .map(|nodes| {
                let statuses = if valid_hashes.contains(&nodes.hash()) {
                    nodes
                        .iter()
                        // Ignore empty nodes (the peer shouldn't have sent them anyway)
                        .filter(|(_, node)| !node.is_empty())
                        .filter_map(|(_, remote_node)| {
                            let local_node_summary = local_nodes
                                .get(&remote_node.hash)
                                .map(|node| node.summary)
                                .unwrap_or(Summary::INCOMPLETE);

                            if local_node_summary.is_outdated(&remote_node.summary) {
                                Some(InnerNodeStatus {
                                    hash: remote_node.hash,
                                    local_block_presence: local_node_summary.block_presence,
                                    remote_block_presence: remote_node.summary.block_presence,
                                })
                            } else {
                                None
                            }
                        })
                        .collect()
                } else {
                    // We need to return statuses for every node set that was passed into this
                    // function, including the orphaned ones. Return empty statuses in that case.
                    Vec::new()
                };

                (nodes.hash(), statuses)
            })
            .collect();

        // Save the nodes to the store
        let nodes: Vec<_> = node_sets
            .iter()
            .filter(|nodes| valid_hashes.contains(&nodes.hash()))
            .flat_map(|nodes| {
                let parent_hash = nodes.hash();
                let local_nodes = &local_nodes;

                nodes
                    .iter()
                    // Ignore empty nodes (the peer shouldn't have sent them anyway)
                    .filter(|(_, node)| !node.is_empty())
                    .map(move |(bucket, node)| {
                        // Inherit the summary from the already stored node with the same hash, if any,
                        // otherwise use `INCOMPLETE`.
                        //
                        // Note this is hack/workaround due to the database schema currently not being
                        // fully normalized. That is, when there is a node that has more than one
                        // parent, we actually represent it as multiple records, each with distinct
                        // parent_hash. The summaries of those records need to be identical (because
                        // they conceptually represent a single node) so we need to do this to copy them
                        // manually. Ideally, we should change the db schema to be normalized, which in
                        // this case would mean to have only one record per node and to represent the
                        // parent-child relation using a separate db table (many-to-many relation).
                        let summary = local_nodes
                            .get(&node.hash)
                            .map(|node| node.summary)
                            .unwrap_or(Summary::INCOMPLETE);

                        (parent_hash, bucket, node.with_summary(summary))
                    })
            })
            .collect();
        let affected_parent_hashes = inner_node::save(&mut self.db, &nodes).await?;
        self.summary_updates.extend(affected_parent_hashes);

        Ok(status_sets)
    }

    pub async fn save_leaf_nodes(
        &mut self,
        node_sets: &[CacheHash<LeafNodes>],
    ) -> Result<HashMap<Hash, LeafNodesStatus>, Error> {
        let node_count = node_sets.iter().map(|nodes| nodes.len()).sum();
        let parent_hashes: Vec<_> = node_sets.iter().map(|nodes| nodes.hash()).collect();
        let valid_parent_hashes =
            index::filter_existing_parents(&mut self.db, &parent_hashes).await?;

        // Block ids referenced from the non-orphaned nodes.
        let mut valid_block_ids = Vec::with_capacity(node_count);

        for nodes in node_sets {
            if !valid_parent_hashes.contains(&nodes.hash()) {
                tracing::warn!("parent node not found");
                continue;
            }

            valid_block_ids.extend(nodes.iter().map(|node| &node.block_id));
        }

        // Blocks that are already stored locally. This happens when an updated snapshot reuses
        // unchanged blocks of a previous one (same locator, same content => same block id) and
        // they share a leaf set with a changed block, so the leaf set gets a new parent hash and
        // its unchanged leaves are received again. No offer is created for such blocks (they are
        // not missing), so their new leaf nodes must be saved as present. Saving them as missing
        // would leave them missing forever: the snapshot never becomes complete, the sync progress
        // never reaches 100% and older snapshots are retained as fallback.
        let stored_block_ids = block::filter_existing(&mut self.db, &valid_block_ids).await?;

        // Non-orphaned nodes, with the block presence reflecting the local store.
        let mut valid_nodes = Vec::with_capacity(node_count);
        // Block ids that are marked as present or expired in the incoming nodes and that are not
        // stored locally.
        let mut present_or_expired_block_ids = Vec::with_capacity(node_count);

        for nodes in node_sets {
            let parent_hash = nodes.hash();

            if !valid_parent_hashes.contains(&parent_hash) {
                continue;
            }

            for node in nodes.iter() {
                if stored_block_ids.contains(&node.block_id) {
                    valid_nodes.push((parent_hash, node.into_present()));
                    continue;
                }

                valid_nodes.push((parent_hash, node.into_missing()));

                if matches!(
                    node.block_presence,
                    SingleBlockPresence::Present | SingleBlockPresence::Expired
                ) {
                    present_or_expired_block_ids.push(node.block_id);
                }
            }
        }

        // Block ids that are present or expired remotely but missing locally.
        let missing_block_ids =
            leaf_node::filter_missing(&mut self.db, &present_or_expired_block_ids).await?;

        // Root node states corresponding to the missing blocks.
        let node_states = if self.quota.is_some() {
            root_node::load_node_states_of_missing(&mut self.db, &missing_block_ids).await?
        } else {
            missing_block_ids
                .iter()
                .map(|block_id| (*block_id, NodeState::Approved))
                .collect()
        };

        let affected_parent_hashes = leaf_node::save(&mut self.db, &valid_nodes).await?;
        self.summary_updates.extend(affected_parent_hashes);

        // Repair leaf nodes that earlier versions saved as missing although their block is stored
        // (see above). `set_present` only touches nodes not already marked present.
        let stored_block_ids: Vec<_> = stored_block_ids.into_iter().collect();
        for (block_id, updates) in leaf_node::set_present(&mut self.db, &stored_block_ids).await? {
            for update in updates {
                self.summary_updates.push(update.parent);
                self.block_id_cache_updates
                    .push((update.encoded_locator, block_id));
            }
        }

        let statuses = node_sets
            .iter()
            .map(|nodes| {
                if !valid_parent_hashes.contains(&nodes.hash()) {
                    return (nodes.hash(), LeafNodesStatus::default());
                }

                // Create the block offer only if the block is `Missing` locally and `Present` or
                // `Expired` remotely.
                //
                // If the block is `Expired` locally we *don't* want to register the offer yet. We
                // only register if after the block's been switched to `Missing` (by either
                // requiring it locally or by someone else requesting it from us). On the other
                // hand, if the block is `Expired` remotely we *do* want to create the offer because
                // that causes the remote peer to switch the block to `Missing` and request it from
                // other peers.
                let new_block_offers = nodes
                    .iter()
                    .filter_map(|node| {
                        let node_state = node_states.get(&node.block_id)?;
                        let offer_state = block_offer_state(*node_state)?;
                        Some((node.block_id, offer_state))
                    })
                    .collect();

                (nodes.hash(), LeafNodesStatus { new_block_offers })
            })
            .collect();
        Ok(statuses)
    }

    pub async fn save_blocks(&mut self, blocks: &[Block]) -> Result<(), Error> {
        let block_ids: Vec<_> = blocks.iter().map(|block| block.id).collect();
        let updates = leaf_node::set_present(&mut self.db, &block_ids).await?;

        let mut writer = BlockWriter::new(&mut self.db);
        for block in blocks {
            if !updates.contains_key(&block.id) {
                continue;
            }
            writer.add(block).await?;
        }
        writer.finish().await?;

        for (block_id, updates) in updates {
            for update in updates {
                self.summary_updates.push(update.parent);
                self.block_id_cache_updates
                    .push((update.encoded_locator, block_id));
            }

            if let Some(tracker) = &self.block_expiration_tracker {
                tracker.handle_block_update(&block_id, false);
            }

            self.new_blocks.push(block_id);
        }

        Ok(())
    }

    /// Commit all pending writes and execute the given callback if and only if the commit completes
    /// successfully.
    pub async fn commit_and_then<F, R>(mut self, f: F) -> Result<R, Error>
    where
        F: FnOnce(CommitStatus) -> R + Send + 'static,
        R: Send + 'static,
    {
        let FinalizeStatus {
            approved_branches,
            rejected_branches,
        } = self.finalize_snapshots().await?;

        let approved_missing_blocks = self
            .load_approved_missing_blocks(&approved_branches)
            .await?;

        let Self {
            db,
            new_blocks,
            block_id_cache,
            block_id_cache_updates,
            ..
        } = self;

        let status = CommitStatus {
            approved_branches,
            rejected_branches,
            approved_missing_blocks,
            new_blocks,
        };

        let output = db
            .commit_and_then(move || {
                block_id_cache.set_present(&block_id_cache_updates);
                f(status)
            })
            .await?;

        Ok(output)
    }

    #[cfg(test)]
    pub async fn commit(self) -> Result<CommitStatus, Error> {
        self.commit_and_then(|status| status).await
    }

    pub(crate) fn id(&self) -> TransactionId {
        self.db.id()
    }

    #[instrument(target = "perf", skip_all, fields(tx_id = %self.id()))]
    async fn finalize_snapshots(&mut self) -> Result<FinalizeStatus, Error> {
        self.summary_updates.sort();
        self.summary_updates.dedup();
        let states = index::update_summaries(&mut self.db, &self.summary_updates).await?;
        self.summary_updates.clear();

        let mut approved_branches = mem::take(&mut self.approved_branches);
        let mut rejected_branches = mem::take(&mut self.rejected_branches);

        for (hash, state) in states {
            match state {
                NodeState::Complete => (),
                NodeState::Approved | NodeState::Incomplete | NodeState::Rejected => continue,
            }

            let approve = if let Some(quota) = self.quota {
                match quota::check(&mut self.db, &hash, quota).await {
                    Ok(()) => true,
                    Err(QuotaError::Exceeded(size)) => {
                        tracing::warn!(?hash, quota = %quota, size = %size, "snapshot rejected - quota exceeded");
                        false
                    }
                    Err(QuotaError::Outdated) => {
                        tracing::debug!(?hash, "snapshot outdated");
                        false
                    }
                    Err(QuotaError::Store(error)) => return Err(error),
                }
            } else {
                true
            };

            if approve {
                // TODO: put node to cache?

                root_node::approve(&mut self.db, &hash)
                    .try_collect_into(&mut approved_branches)
                    .await?;
            } else {
                root_node::reject(&mut self.db, &hash)
                    .try_collect_into(&mut rejected_branches)
                    .await?;
            }
        }

        approved_branches.sort();
        approved_branches.dedup();

        rejected_branches.sort();
        rejected_branches.dedup();

        Ok(FinalizeStatus {
            approved_branches,
            rejected_branches,
        })
    }

    async fn load_approved_missing_blocks(
        &mut self,
        branches: &[PublicKey],
    ) -> Result<HashSet<BlockId>, Error> {
        let mut output = HashSet::default();

        if self.quota.is_some() {
            for branch_id in branches {
                block_ids::missing_block_ids_in_branch(&mut self.db, branch_id)
                    .try_collect_into(&mut output)
                    .await?;
            }
        }

        Ok(output)
    }
}

pub(crate) struct ClientReader {
    db: db::ReadTransaction,
    quota: Option<StorageSize>,
}

impl ClientReader {
    pub(super) async fn begin(mut db: db::ReadTransaction) -> Result<Self, Error> {
        let quota = repository::quota::get(&mut db).await?;

        Ok(Self { db, quota })
    }

    pub fn as_mut(&mut self) -> ClientReaderMut<'_> {
        ClientReaderMut {
            db: &mut self.db,
            quota: &self.quota,
        }
    }
}

pub(crate) struct ClientReaderMut<'a> {
    db: &'a mut db::ReadTransaction,
    quota: &'a Option<StorageSize>,
}

impl ClientReaderMut<'_> {
    /// Loads the state that should be used for offers for the given block.
    pub async fn load_block_offer_state(
        &mut self,
        block_id: &BlockId,
    ) -> Result<Option<BlockOfferState>, Error> {
        if self.quota.is_some() {
            let node_state =
                root_node::load_node_states_of_missing(self.db, slice::from_ref(block_id))
                    .await?
                    .into_values()
                    .next()
                    .unwrap_or(NodeState::Rejected);
            Ok(block_offer_state(node_state))
        } else {
            match leaf_node::load_block_presence(self.db, block_id).await? {
                Some(SingleBlockPresence::Missing) | Some(SingleBlockPresence::Expired) => {
                    Ok(Some(BlockOfferState::Approved))
                }
                Some(SingleBlockPresence::Present) | None => Ok(None),
            }
        }
    }

    pub fn id(&self) -> TransactionId {
        self.db.id()
    }
}

pub(crate) struct InnerNodeStatus {
    pub hash: Hash,
    pub local_block_presence: MultiBlockPresence,
    pub remote_block_presence: MultiBlockPresence,
}

#[derive(Default)]
pub(crate) struct LeafNodesStatus {
    /// New blocks offered by the received nodes together with their root node states.
    pub new_block_offers: Vec<(BlockId, BlockOfferState)>,
}

pub(crate) struct CommitStatus {
    /// Branches that became approved during this commit.
    pub approved_branches: Vec<PublicKey>,
    /// Branches that became rejected due to failed quota check during this commit
    pub rejected_branches: Vec<PublicKey>,
    /// Missing blocks referenced from the newly approved branches.
    pub approved_missing_blocks: HashSet<BlockId>,
    /// Newly written blocks.
    pub new_blocks: Vec<BlockId>,
}

struct FinalizeStatus {
    approved_branches: Vec<PublicKey>,
    rejected_branches: Vec<PublicKey>,
}

fn block_offer_state(root_node_state: NodeState) -> Option<BlockOfferState> {
    match root_node_state {
        NodeState::Approved => Some(BlockOfferState::Approved),
        NodeState::Complete | NodeState::Incomplete => Some(BlockOfferState::Pending),
        NodeState::Rejected => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::Changeset;
    use super::*;
    use crate::{
        access_control::WriteSecrets,
        protocol::{
            BlockContent, EMPTY_INNER_HASH, MultiBlockPresence, SingleBlockPresence,
            test_utils::Snapshot,
        },
        store::{SnapshotWriter, Store},
        version_vector::VersionVector,
    };
    use futures_util::{StreamExt, TryStreamExt};
    use rand::{RngExt, SeedableRng, rngs::StdRng};

    mod future {
        pub use futures_util::future::join;
        pub use std::future::ready;
    }

    #[tokio::test]
    async fn save_valid_empty_root_node() {
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let remote_id = PublicKey::random();
        let secrets = WriteSecrets::random();

        // Initially the remote branch doesn't exist
        assert!(
            store
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&remote_id)
                .try_next()
                .await
                .unwrap()
                .is_none()
        );

        // Save root node received from a remote replica.
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *EMPTY_INNER_HASH,
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::None,
            )
            .await
            .unwrap();
        let status = writer.commit().await.unwrap();

        assert_eq!(status.approved_branches, [remote_id]);
        assert!(status.approved_missing_blocks.is_empty());
        assert!(status.new_blocks.is_empty());

        // The remote branch now exist.
        assert!(
            store
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&remote_id)
                .try_next()
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn save_duplicate_root_node() {
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let remote_id = PublicKey::random();
        let secrets = WriteSecrets::random();

        let snapshot = Snapshot::generate(&mut rand::rng(), 1);
        let proof = Proof::new(
            remote_id,
            VersionVector::first(remote_id),
            *snapshot.root_hash(),
            &secrets.write_keys,
        );

        // Receive root node for the first time.
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(proof.clone(), &MultiBlockPresence::None)
            .await
            .unwrap();
        writer.commit().await.unwrap();

        // Receiving it again is a no-op.
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(proof, &MultiBlockPresence::None)
            .await
            .unwrap();
        let status = writer.commit().await.unwrap();

        assert!(status.approved_branches.is_empty());

        assert_eq!(
            store
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&remote_id)
                .filter(|node| future::ready(node.is_ok()))
                .count()
                .await,
            1
        )
    }

    #[tokio::test]
    async fn save_root_node_with_existing_hash() {
        let mut rng = rand::rng();

        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);

        let local_id = PublicKey::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        // Create one block locally
        let block: Block = rng.random();
        let locator = rng.random();

        let mut tx = store.begin_write().await.unwrap();
        let mut changeset = Changeset::new();

        changeset.link_block(locator, block.id, SingleBlockPresence::Present);
        changeset.write_block(block);
        changeset
            .apply(&mut tx, &local_id, &secrets.write_keys)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        // Receive root node with the same hash as the current local one but different writer id.
        let root = store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node(&local_id, RootNodeFilter::Any)
            .await
            .unwrap();

        assert!(root.summary.state.is_approved());
        let root_hash = root.proof.hash;
        let root_vv = root.proof.version_vector.clone();

        let proof = Proof::new(remote_id, root_vv, root_hash, &secrets.write_keys);

        let mut writer = store.begin_client_write().await.unwrap();
        let status = writer
            .save_root_node(proof, &MultiBlockPresence::None)
            .await
            .unwrap();
        assert_eq!(status, RootNodeStatus::Outdated);
        writer.commit().await.unwrap();

        assert!(
            store
                .acquire_read()
                .await
                .unwrap()
                .load_latest_approved_root_node(&local_id, RootNodeFilter::Any)
                .await
                .unwrap()
                .summary
                .state
                .is_approved()
        );
    }

    #[tokio::test]
    async fn save_root_node_with_existing_hash_and_greater_vv() {
        let mut rng = rand::rng();

        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);

        let local_id = PublicKey::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        // Create one block locally
        let block: Block = rng.random();
        let locator = rng.random();

        let mut tx = store.begin_write().await.unwrap();
        let mut changeset = Changeset::new();

        changeset.link_block(locator, block.id, SingleBlockPresence::Present);
        changeset.write_block(block);
        changeset
            .apply(&mut tx, &local_id, &secrets.write_keys)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let root = store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node(&local_id, RootNodeFilter::Any)
            .await
            .unwrap();

        // Receive root node with the same hash as the local one, but from a different writer and
        // with a greater vv (e.g., the remote replica merged our branch without any changes of
        // its own).
        let proof = Proof::new(
            remote_id,
            root.proof.version_vector.clone().incremented(remote_id),
            root.proof.hash,
            &secrets.write_keys,
        );

        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(proof, &MultiBlockPresence::None)
            .await
            .unwrap();
        let status = writer.commit().await.unwrap();

        // The remote branch must be reported as approved, otherwise nobody would get notified about
        // it.
        assert_eq!(status.approved_branches, [remote_id]);

        assert!(
            store
                .acquire_read()
                .await
                .unwrap()
                .load_latest_approved_root_node(&remote_id, RootNodeFilter::Any)
                .await
                .unwrap()
                .summary
                .state
                .is_approved()
        );
    }

    #[tokio::test]
    async fn save_bumped_root_node() {
        let mut rng = rand::rng();

        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);

        let branch_id = PublicKey::random();

        let snapshot = Snapshot::generate(&mut rng, 1);
        let vv0 = VersionVector::first(branch_id);

        SnapshotWriter::begin(&store, &snapshot)
            .await
            .save_nodes(&secrets.write_keys, branch_id, vv0.clone())
            .await
            .commit()
            .await;

        let node = store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node(&branch_id, RootNodeFilter::Any)
            .await
            .unwrap();
        assert_eq!(node.proof.version_vector, vv0);
        assert_eq!(node.summary.state, NodeState::Approved);

        // Receive root node with the same hash as before but greater vv.
        let vv1 = vv0.incremented(branch_id);
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    branch_id,
                    vv1.clone(),
                    *snapshot.root_hash(),
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::None,
            )
            .await
            .unwrap();
        writer.commit().await.unwrap();

        let node = store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node(&branch_id, RootNodeFilter::Any)
            .await
            .unwrap();
        assert_eq!(node.proof.version_vector, vv1);
        assert_eq!(node.summary.state, NodeState::Approved);
    }

    mod receive_and_create_root_node {
        use super::*;
        use rand::RngExt;
        use tokio::task;

        #[tokio::test]
        async fn local_then_remove() {
            case(TaskOrder::LocalThenRemote).await
        }

        #[tokio::test]
        async fn remote_then_local() {
            case(TaskOrder::RemoteThenLocal).await
        }

        #[tokio::test]
        async fn concurrent() {
            case(TaskOrder::Concurrent).await
        }

        enum TaskOrder {
            LocalThenRemote,
            RemoteThenLocal,
            Concurrent,
        }

        async fn case(order: TaskOrder) {
            let mut rng = StdRng::seed_from_u64(0);
            let (_base_dir, pool) = db::create_temp().await.unwrap();
            let store = Store::new(pool);
            let secrets = WriteSecrets::random();

            let local_id = PublicKey::generate(&mut rng);

            let locator_0 = rng.random();
            let block_id_0_0 = rng.random();
            let block_id_0_1 = rng.random();

            let locator_1 = rng.random();
            let block_1: Block = rng.random();

            let locator_2 = rng.random();
            let block_id_2 = rng.random();

            // Insert one present and two missing, so the root block presence is `Some`
            let mut tx = store.begin_write().await.unwrap();
            let mut changeset = Changeset::new();

            for (locator, block_id, presence) in [
                (locator_0, block_id_0_0, SingleBlockPresence::Present),
                (locator_1, block_1.id, SingleBlockPresence::Missing),
                (locator_2, block_id_2, SingleBlockPresence::Missing),
            ] {
                changeset.link_block(locator, block_id, presence);
            }

            changeset
                .apply(&mut tx, &local_id, &secrets.write_keys)
                .await
                .unwrap();
            tx.commit().await.unwrap();

            let root_node_0 = store
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&local_id)
                .try_next()
                .await
                .unwrap()
                .unwrap();

            // Mark one of the missing block as present so the block presences are different (but still
            // `Some`).
            let mut writer = store.begin_client_write().await.unwrap();
            writer.save_blocks(slice::from_ref(&block_1)).await.unwrap();
            writer.commit().await.unwrap();

            // Receive the same node we already have. The hashes and version vectors are equal but the
            // block presences are different (and both are `Some`) so the received node is considered
            // up-to-date.
            let remote_task = async {
                let mut writer = store.begin_client_write().await.unwrap();
                writer
                    .save_root_node(
                        root_node_0.proof.clone(),
                        &root_node_0.summary.block_presence,
                    )
                    .await
                    .unwrap();
                writer.commit().await.unwrap();
            };

            // Create a new snapshot locally
            let local_task = async {
                // This transaction will block `remote_task` until it is committed.
                let mut tx = store.begin_write().await.unwrap();

                // yield a bit to give `remote_task` chance to run until it needs to begin its own
                // transaction.
                for _ in 0..100 {
                    task::yield_now().await;
                }

                let mut changeset = Changeset::new();
                changeset.link_block(locator_0, block_id_0_1, SingleBlockPresence::Present);
                changeset.bump(tx.version_vector_bump(&local_id).await.unwrap());
                changeset
                    .apply(&mut tx, &local_id, &secrets.write_keys)
                    .await
                    .unwrap();

                tx.commit().await.unwrap();
            };

            match order {
                TaskOrder::LocalThenRemote => {
                    local_task.await;
                    remote_task.await;
                }
                TaskOrder::RemoteThenLocal => {
                    remote_task.await;
                    local_task.await;
                }
                TaskOrder::Concurrent => {
                    future::join(remote_task, local_task).await;
                }
            }

            let root_node_1 = store
                .acquire_read()
                .await
                .unwrap()
                .load_root_nodes_by_writer(&local_id)
                .try_next()
                .await
                .unwrap()
                .unwrap();

            // In all three cases the locally created snapshot must be newer than the received one:
            // - In the local-then-remote case, the remote is outdated by the time it's received and so
            //   it's not even inserted.
            // - In the remote-then-local case, the remote one is inserted first but then the local one
            //   overwrites it
            // - In the concurrent case, the remote is still up-to-date when its started to get received
            //   but the local is holding a db transaction so the remote can't proceed until the local one
            //   commits it, and so by the time the transaction is committed, the remote is no longer
            //   up-to-date.
            assert!(root_node_1.proof.version_vector > root_node_0.proof.version_vector);
        }
    }

    #[tokio::test]
    async fn save_valid_child_nodes() {
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::random();
        let remote_id = PublicKey::random();

        let snapshot = Snapshot::generate(&mut rand::rng(), 1);

        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *snapshot.root_hash(),
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::None,
            )
            .await
            .unwrap();
        writer.commit().await.unwrap();

        {
            let mut writer = store.begin_client_write().await.unwrap();
            writer
                .save_inner_nodes(
                    &snapshot
                        .inner_sets()
                        .map(|(_, nodes)| nodes.clone().into())
                        .collect::<Vec<_>>(),
                )
                .await
                .unwrap();
            writer.commit().await.unwrap();

            for (hash, _) in snapshot.inner_sets() {
                assert!(
                    !store
                        .acquire_read()
                        .await
                        .unwrap()
                        .load_inner_nodes(hash)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
        }

        {
            let mut writer = store.begin_client_write().await.unwrap();
            writer
                .save_leaf_nodes(
                    &snapshot
                        .leaf_sets()
                        .map(|(_, nodes)| nodes.clone().into())
                        .collect::<Vec<_>>(),
                )
                .await
                .unwrap();
            writer.commit().await.unwrap();

            for (hash, _) in snapshot.leaf_sets() {
                assert!(
                    !store
                        .acquire_read()
                        .await
                        .unwrap()
                        .load_leaf_nodes(hash)
                        .await
                        .unwrap()
                        .is_empty()
                );
            }
        }
    }

    #[tokio::test]
    async fn save_child_nodes_with_missing_root_parent() {
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let snapshot = Snapshot::generate(&mut rand::rng(), 1);

        // Try to save the inner nodes
        let mut writer = store.begin_client_write().await.unwrap();
        let status_sets = writer
            .save_inner_nodes(
                &snapshot
                    .inner_sets()
                    .map(|(_, nodes)| nodes.clone().into())
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        assert!(status_sets.values().all(|statuses| statuses.is_empty()));
        writer.commit().await.unwrap();

        // The orphaned inner nodes were not written to the db.
        for (hash, _) in snapshot.inner_sets() {
            let inner_nodes = store
                .acquire_read()
                .await
                .unwrap()
                .load_inner_nodes(hash)
                .await
                .unwrap();
            assert!(inner_nodes.is_empty());
        }

        // Try to save the leaf nodes
        let mut writer = store.begin_client_write().await.unwrap();

        let leaf_node_statuses = writer
            .save_leaf_nodes(
                &snapshot
                    .leaf_sets()
                    .map(|(_, nodes)| nodes.clone().into())
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();
        assert!(
            leaf_node_statuses
                .values()
                .all(|status| status.new_block_offers.is_empty())
        );

        let status = writer.commit().await.unwrap();
        assert!(status.approved_branches.is_empty());

        // The orphaned leaf nodes were not written to the db.
        for hash in leaf_node_statuses.keys() {
            let leaf_nodes = store
                .acquire_read()
                .await
                .unwrap()
                .load_leaf_nodes(hash)
                .await
                .unwrap();
            assert!(leaf_nodes.is_empty());
        }
    }

    #[tokio::test]
    async fn save_valid_blocks() {
        crate::test_utils::init_log();

        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::random();
        let branch_id = PublicKey::random();
        let snapshot = Snapshot::generate(&mut rand::rng(), 5);

        SnapshotWriter::begin(&store, &snapshot)
            .await
            .save_nodes(
                &secrets.write_keys,
                branch_id,
                VersionVector::first(branch_id),
            )
            .await
            .save_blocks()
            .await
            .commit()
            .await;

        let mut reader = store.acquire_read().await.unwrap();

        for (id, block) in snapshot.blocks() {
            let mut content = BlockContent::new();
            let nonce = reader.read_block(id, &mut content).await.unwrap();

            assert_eq!(&content[..], &block.content[..]);
            assert_eq!(nonce, block.nonce);
            assert_eq!(BlockId::new(&content, &nonce), *id);
        }
    }

    #[tokio::test]
    async fn save_orphaned_block() {
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let snapshot = Snapshot::generate(&mut rand::rng(), 1);

        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_blocks(&snapshot.blocks().values().cloned().collect::<Vec<_>>())
            .await
            .unwrap();
        writer.commit().await.unwrap();

        let mut reader = store.acquire_read().await.unwrap();
        for id in snapshot.blocks().keys() {
            assert!(!reader.block_exists(id).await.unwrap());
        }
    }

    #[tokio::test]
    async fn update_incomplete_snapshot_by_removing_blocks() {
        let mut rng = rand::rng();
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let branch_id = PublicKey::generate(&mut rng);
        let snapshot = Snapshot::generate(&mut rng, 2);

        let block_to_remove = snapshot.blocks().keys().copied().next().unwrap();

        let vv1 = VersionVector::first(branch_id);
        let mut writer = SnapshotWriter::begin(&store, &snapshot)
            .await
            .save_root_nodes(&secrets.write_keys, branch_id, vv1.clone())
            .await
            .save_inner_nodes()
            .await;

        writer
            .client_writer()
            .save_leaf_nodes(
                &snapshot
                    .leaf_sets()
                    // Skip the leaf nodes that point to the block to be removed.
                    .filter(|(_, nodes)| !nodes.iter().any(|node| node.block_id == block_to_remove))
                    .map(|(_, nodes)| nodes.clone().into())
                    .collect::<Vec<_>>(),
            )
            .await
            .unwrap();

        writer.commit().await;

        // Verify the latest snapshot is incomplete
        let node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&branch_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.summary.state, NodeState::Incomplete);

        // Remove the block
        let snapshot = Snapshot::from_present_blocks(
            snapshot
                .locators_and_blocks()
                .filter(|(_, block)| block.id != block_to_remove)
                .map(|(locator, block)| (*locator, block.clone())),
        );

        let vv2 = vv1.incremented(branch_id);
        SnapshotWriter::begin(&store, &snapshot)
            .await
            .save_nodes(&secrets.write_keys, branch_id, vv2)
            .await
            .commit()
            .await;

        // Verify the latest snapshot is now complete
        let node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&branch_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.summary.state, NodeState::Approved);
    }

    // Receive a remote root node, then create a local snapshot with the same hash before the
    // remote child nodes are received. The remote snapshot must become complete right away,
    // without having to receive its child nodes.
    #[tokio::test]
    async fn complete_remote_snapshot_whose_nodes_were_created_locally() {
        let mut rng = StdRng::seed_from_u64(0);
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let local_id = PublicKey::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        let snapshot = Snapshot::generate(&mut rng, 5);

        // Receive the remote root node
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *snapshot.root_hash(),
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::Full,
            )
            .await
            .unwrap();
        writer.commit().await.unwrap();

        // Create identical snapshot locally
        let mut tx = store.begin_write().await.unwrap();
        let mut changeset = Changeset::new();
        for node in snapshot.leaf_nodes() {
            changeset.link_block(node.locator, node.block_id, SingleBlockPresence::Present);
        }
        changeset.bump(tx.version_vector_bump(&local_id).await.unwrap());
        changeset
            .apply(&mut tx, &local_id, &secrets.write_keys)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let local_node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&local_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(local_node.proof.hash, *snapshot.root_hash());

        let remote_node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&remote_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remote_node.summary.state, NodeState::Approved);
    }

    // Receive a remote root node and its children, then create a local snapshot that is different
    // from the remote one but shares some of its subtrees. The remote nodes shared with the local
    // snapshot must become complete right away, without having to receive their child nodes.
    #[tokio::test]
    async fn complete_remote_nodes_shared_with_local_snapshot() {
        let mut rng = StdRng::seed_from_u64(0);
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let local_id = PublicKey::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        let shared: (Hash, Block) = rng.random();
        let remote_only: (Hash, Block) = rng.random();
        let local_only: (Hash, Block) = rng.random();

        let remote_snapshot = Snapshot::from_present_blocks([shared.clone(), remote_only]);
        let local_snapshot = Snapshot::from_present_blocks([shared, local_only]);

        // Children of the remote root that are also in the local snapshot.
        let shared_hashes: HashSet<_> = remote_snapshot
            .get_inner_set(remote_snapshot.root_hash())
            .unwrap()
            .into_iter()
            .map(|(_, node)| node.hash)
            .filter(|hash| local_snapshot.inner_nodes().any(|node| node.hash == *hash))
            .collect();

        // Sanity check: the snapshots differ but they share at least one subtree.
        assert_ne!(remote_snapshot.root_hash(), local_snapshot.root_hash());
        assert!(!shared_hashes.is_empty());

        // Receive the remote root node and its children
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *remote_snapshot.root_hash(),
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::Full,
            )
            .await
            .unwrap();
        writer
            .save_inner_nodes(&[remote_snapshot
                .get_inner_set(remote_snapshot.root_hash())
                .unwrap()
                .clone()
                .into()])
            .await
            .unwrap();
        writer.commit().await.unwrap();

        // Create the local snapshot
        let mut tx = store.begin_write().await.unwrap();
        let mut changeset = Changeset::new();
        for node in local_snapshot.leaf_nodes() {
            changeset.link_block(node.locator, node.block_id, SingleBlockPresence::Present);
        }
        changeset.bump(tx.version_vector_bump(&local_id).await.unwrap());
        changeset
            .apply(&mut tx, &local_id, &secrets.write_keys)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let remote_nodes = store
            .acquire_read()
            .await
            .unwrap()
            .load_inner_nodes(remote_snapshot.root_hash())
            .await
            .unwrap();

        for (_, node) in &remote_nodes {
            if shared_hashes.contains(&node.hash) {
                assert_eq!(node.summary.state, NodeState::Complete);
            }
        }
    }

    // Receive the whole remote snapshot except a subtree that is shared with a local snapshot, then
    // create the local snapshot. This completes the shared subtree, which must also complete the
    // remote snapshot, even though the shared nodes have multiple parents (one in the remote
    // snapshot and one in the local one).
    #[tokio::test]
    async fn complete_remote_snapshot_by_creating_shared_subtree_locally() {
        let mut rng = StdRng::seed_from_u64(0);
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let local_id = PublicKey::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        let shared: (Hash, Block) = rng.random();
        let remote_only: (Hash, Block) = rng.random();
        let local_only: (Hash, Block) = rng.random();

        let remote_snapshot = Snapshot::from_present_blocks([shared.clone(), remote_only]);
        let local_snapshot = Snapshot::from_present_blocks([shared, local_only]);

        // Children of the remote root that are also in the local snapshot.
        let shared_hashes: HashSet<_> = remote_snapshot
            .get_inner_set(remote_snapshot.root_hash())
            .unwrap()
            .into_iter()
            .map(|(_, node)| node.hash)
            .filter(|hash| local_snapshot.inner_nodes().any(|node| node.hash == *hash))
            .collect();

        // Sanity check: the snapshots differ but they share at least one subtree.
        assert_ne!(remote_snapshot.root_hash(), local_snapshot.root_hash());
        assert!(!shared_hashes.is_empty());

        // Receive the remote snapshot, except the descendants of the shared nodes.
        let mut writer = store.begin_client_write().await.unwrap();
        writer
            .save_root_node(
                Proof::new(
                    remote_id,
                    VersionVector::first(remote_id),
                    *remote_snapshot.root_hash(),
                    &secrets.write_keys,
                ),
                &MultiBlockPresence::Full,
            )
            .await
            .unwrap();

        let mut skipped = shared_hashes;
        for (parent_hash, nodes) in remote_snapshot.inner_sets() {
            if skipped.contains(parent_hash) {
                skipped.extend(nodes.into_iter().map(|(_, node)| node.hash));
            } else {
                writer
                    .save_inner_nodes(&[nodes.clone().into()])
                    .await
                    .unwrap();
            }
        }
        for (parent_hash, nodes) in remote_snapshot.leaf_sets() {
            if !skipped.contains(parent_hash) {
                writer
                    .save_leaf_nodes(&[nodes.clone().into()])
                    .await
                    .unwrap();
            }
        }
        writer.commit().await.unwrap();

        let remote_node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&remote_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remote_node.summary.state, NodeState::Incomplete);

        // Create the local snapshot
        let mut tx = store.begin_write().await.unwrap();
        let mut changeset = Changeset::new();
        for node in local_snapshot.leaf_nodes() {
            changeset.link_block(node.locator, node.block_id, SingleBlockPresence::Present);
        }
        changeset.bump(tx.version_vector_bump(&local_id).await.unwrap());
        changeset
            .apply(&mut tx, &local_id, &secrets.write_keys)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        let remote_node = store
            .acquire_read()
            .await
            .unwrap()
            .load_root_nodes_by_writer(&remote_id)
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(remote_node.summary.state, NodeState::Approved);
    }

    // Receive a complete remote snapshot, then an updated one that adds a block to the same leaf
    // set. The unchanged leaf (same locator and block id) is received again under a new parent.
    // Its block is already stored, so it must be saved as present and the updated snapshot must
    // become complete once only the new block is received.
    #[tokio::test]
    async fn receive_updated_snapshot_reusing_stored_block() {
        let mut rng = StdRng::seed_from_u64(0);
        let (_base_dir, pool) = db::create_temp().await.unwrap();
        let store = Store::new(pool);
        let secrets = WriteSecrets::generate(&mut rng);
        let remote_id = PublicKey::generate(&mut rng);

        let (old_locator, old_block): (Hash, Block) = rng.random();
        let snapshot_v1 = Snapshot::from_present_blocks([(old_locator, old_block.clone())]);
        let vv1 = VersionVector::first(remote_id);

        SnapshotWriter::begin(&store, &snapshot_v1)
            .await
            .save_nodes(&secrets.write_keys, remote_id, vv1.clone())
            .await
            .save_blocks()
            .await
            .commit()
            .await;

        // Buckets are selected by the leading locator bytes, so changing only the last byte keeps
        // the new locator in the same leaf set as the old one.
        let mut new_locator: [u8; Hash::SIZE] = old_locator.into();
        new_locator[Hash::SIZE - 1] ^= 1;
        let new_locator = Hash::from(new_locator);
        let new_block: Block = rng.random();
        let new_block_id = new_block.id;

        let snapshot_v2 = Snapshot::from_present_blocks([
            (old_locator, old_block.clone()),
            (new_locator, new_block.clone()),
        ]);
        let (leaf_parent, _) = snapshot_v2.leaf_sets().next().unwrap();
        assert_eq!(snapshot_v2.leaf_sets().count(), 1);
        assert!(snapshot_v1.get_leaf_set(leaf_parent).is_none());

        SnapshotWriter::begin(&store, &snapshot_v2)
            .await
            .save_nodes(&secrets.write_keys, remote_id, vv1.incremented(remote_id))
            .await
            .commit()
            .await;

        let leaf_nodes = store
            .acquire_read()
            .await
            .unwrap()
            .load_leaf_nodes(leaf_parent)
            .await
            .unwrap();
        assert_eq!(
            leaf_nodes.get(&old_locator).unwrap().block_presence,
            SingleBlockPresence::Present
        );
        assert_eq!(
            leaf_nodes.get(&new_locator).unwrap().block_presence,
            SingleBlockPresence::Missing
        );

        // Receive only the new block.
        let mut writer = store.begin_client_write().await.unwrap();
        writer.save_blocks(&[new_block]).await.unwrap();
        writer.commit().await.unwrap();

        let root_node = store
            .acquire_read()
            .await
            .unwrap()
            .load_latest_approved_root_node(&remote_id, RootNodeFilter::Any)
            .await
            .unwrap();
        assert_eq!(root_node.proof.hash, *snapshot_v2.root_hash());
        assert_eq!(root_node.summary.block_presence, MultiBlockPresence::Full);

        let mut reader = store.acquire_read().await.unwrap();
        let mut content = BlockContent::new();
        reader
            .read_block(&new_block_id, &mut content)
            .await
            .unwrap();
    }
}
