use super::{
    ReadTransaction, WriteTransaction, error::Error, index, inner_node, leaf_node, root_node,
};
use crate::{
    crypto::{
        Hash, Hashable,
        sign::{Keypair, PublicKey},
    },
    future::TryStreamExt,
    protocol::{
        BlockId, EMPTY_INNER_HASH, EMPTY_LEAF_HASH, INNER_LAYER_COUNT, InnerNode, InnerNodes,
        LeafNodes, NodeState, Proof, RootNodeFilter, RootNodeKind, SingleBlockPresence, Summary,
        get_bucket,
    },
    version_vector::VersionVector,
};
use std::{
    collections::{BTreeMap, HashSet, btree_map::Entry},
    fmt,
    ops::Range,
};

/// Helper structure for creating new snapshots in the index. It represents the set of nodes that
/// are different compared to the current snapshot.
pub(super) struct Patch {
    branch_id: PublicKey,
    vv: VersionVector,
    root_hash: Hash,
    root_summary: Summary,
    inners: BTreeMap<Key, InnerNodes>,
    leaves: BTreeMap<Key, LeafNodes>,
}

impl Patch {
    pub async fn new(tx: &mut ReadTransaction, branch_id: PublicKey) -> Result<Self, Error> {
        let (vv, root_hash, root_summary) = match tx
            .load_latest_approved_root_node_unpinned(&branch_id, RootNodeFilter::Any)
            .await
        {
            Ok(node) => {
                let hash = node.proof.hash;
                (node.proof.into_version_vector(), hash, node.summary)
            }
            Err(Error::BranchNotFound) => (
                VersionVector::new(),
                *EMPTY_INNER_HASH,
                Summary {
                    state: NodeState::Approved,
                    block_presence: crate::protocol::MultiBlockPresence::Full,
                },
            ),
            Err(error) => return Err(error),
        };

        Ok(Self {
            branch_id,
            vv,
            root_hash,
            root_summary,
            inners: BTreeMap::new(),
            leaves: BTreeMap::new(),
        })
    }

    pub fn version_vector(&self) -> &VersionVector {
        &self.vv
    }

    pub async fn insert(
        &mut self,
        tx: &mut ReadTransaction,
        encoded_locator: Hash,
        block_id: BlockId,
        block_presence: SingleBlockPresence,
    ) -> Result<bool, Error> {
        let nodes = self.fetch(tx, &encoded_locator).await?;
        let changed = nodes.insert(encoded_locator, block_id, block_presence);

        Ok(changed)
    }

    pub async fn remove(
        &mut self,
        tx: &mut ReadTransaction,
        encoded_locator: &Hash,
        expected_block_id: Option<&BlockId>,
    ) -> Result<bool, Error> {
        let nodes = self.fetch(tx, encoded_locator).await?;

        let old = if let Some(block_id) = expected_block_id {
            nodes.remove_if(encoded_locator, block_id)
        } else {
            nodes.remove(encoded_locator)
        };

        Ok(old.is_some())
    }

    pub async fn save(
        mut self,
        tx: &mut WriteTransaction,
        bump: VersionVector,
        write_keys: &Keypair,
    ) -> Result<(), Error> {
        self.recalculate();
        self.save_children(tx).await?;
        self.save_root(tx, bump, write_keys).await?;

        Ok(())
    }

    async fn fetch<'a>(
        &'a mut self,
        tx: &'_ mut ReadTransaction,
        encoded_locator: &'_ Hash,
    ) -> Result<&'a mut LeafNodes, Error> {
        let mut parent_hash = self.root_hash;
        let mut key = Key::ROOT;

        for layer in 0..INNER_LAYER_COUNT {
            let bucket = get_bucket(encoded_locator, layer);
            let nodes = match self.inners.entry(key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(tx.load_inner_nodes(&parent_hash).await?),
            };

            parent_hash = nodes
                .get(bucket)
                .map(|node| node.hash)
                .unwrap_or_else(|| empty_hash(layer));

            key = key.child(bucket);
        }

        let nodes = match self.leaves.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(tx.load_leaf_nodes(&parent_hash).await?),
        };

        Ok(nodes)
    }

    fn recalculate(&mut self) {
        for (key, nodes) in &self.leaves {
            let (parent_key, bucket) = key.parent_and_bucket();
            let parent_nodes = self.inners.entry(parent_key).or_default();

            if !nodes.is_empty() {
                let hash = nodes.hash();
                let summary = Summary::from_leaves(nodes);

                parent_nodes.insert(bucket, InnerNode::new(hash, summary));
            } else {
                parent_nodes.remove(bucket);
            }
        }

        let mut stash = Vec::new();

        for layer in (1..INNER_LAYER_COUNT).rev() {
            for (key, nodes) in self.inners.range(Key::range(layer)) {
                let (parent_key, bucket) = key.parent_and_bucket();

                if !nodes.is_empty() {
                    let hash = nodes.hash();
                    let summary = Summary::from_inners(nodes);

                    stash.push((parent_key, bucket, Some((hash, summary))));
                } else {
                    stash.push((parent_key, bucket, None));
                }
            }

            for (parent_key, bucket, hash_and_summary) in stash.drain(..) {
                let parent_nodes = self.inners.entry(parent_key).or_default();

                if let Some((hash, summary)) = hash_and_summary {
                    parent_nodes.insert(bucket, InnerNode::new(hash, summary));
                } else {
                    parent_nodes.remove(bucket);
                }
            }
        }

        if let Some(nodes) = self.inners.get(&Key::ROOT) {
            self.root_hash = nodes.hash();
            self.root_summary = Summary::from_inners(nodes).with_state(NodeState::Approved);
        }
    }

    async fn save_children(&mut self, tx: &mut WriteTransaction) -> Result<(), Error> {
        let mut stack = vec![(self.root_hash, Key::ROOT)];

        let mut inner_nodes = Vec::new();
        let mut leaf_nodes = Vec::new();

        // Nodes which need to have their summaries updated.
        let mut summary_updates = Vec::new();

        // Collect the nodes to be saved
        while let Some((parent_hash, key)) = stack.pop() {
            if (key.layer as usize) < INNER_LAYER_COUNT {
                if let Some(nodes) = self.inners.remove(&key) {
                    summary_updates.push(parent_hash);
                    inner_nodes.extend(
                        nodes
                            .iter()
                            .map(|(bucket, node)| (parent_hash, bucket, *node)),
                    );

                    for (bucket, node) in &nodes {
                        stack.push((node.hash, key.child(bucket)));
                    }
                }
            } else if let Some(nodes) = self.leaves.remove(&key) {
                summary_updates.push(parent_hash);
                leaf_nodes.extend(nodes.iter().map(|node| (parent_hash, *node)));
            }
        }

        // Only update summaries of nodes that already exist. New nodes are already created with
        // correct summaries so don't need to be updated.
        let mut summary_updates: Vec<_> = index::filter_existing_parents(tx.db(), &summary_updates)
            .await?
            .into_iter()
            .collect();

        // Save the nodes to the store
        let mut updated_parents = HashSet::new();
        updated_parents.extend(inner_node::save(tx.db(), &inner_nodes).await?);
        updated_parents.extend(leaf_node::save(tx.db(), &leaf_nodes).await?);

        // Only update summaries of nodes which received new child nodes.
        summary_updates.retain(|hash| updated_parents.contains(hash));

        let updated_roots = index::update_summaries(tx.db(), &summary_updates).await?;

        // Approve the remote root nodes that became complete.
        // TODO: quota check
        // TODO: emit notification about approved/rejected remote snapshots
        for (hash, state) in updated_roots {
            match state {
                NodeState::Complete => (),
                NodeState::Approved | NodeState::Rejected | NodeState::Incomplete => continue,
            }

            root_node::approve(tx.db(), &hash).try_consume().await?;
        }

        debug_assert!(self.inners.values().all(|nodes| nodes.is_empty()));
        debug_assert!(self.leaves.values().all(|nodes| nodes.is_empty()));

        Ok(())
    }

    async fn save_root(
        mut self,
        tx: &mut WriteTransaction,
        bump: VersionVector,
        write_keys: &Keypair,
    ) -> Result<(), Error> {
        let db = tx.db();

        self.vv.merge(&bump);

        let new_proof = Proof::new(self.branch_id, self.vv, self.root_hash, write_keys);

        let (root_node, kind) =
            root_node::create(db, new_proof, self.root_summary, RootNodeFilter::Any).await?;

        match kind {
            RootNodeKind::Published => root_node::remove_older(db, &root_node).await?,
            RootNodeKind::Draft => (),
        }

        tracing::debug!(
            vv = ?root_node.proof.version_vector,
            hash = ?root_node.proof.hash,
            branch_id = ?root_node.proof.writer_id,
            block_presence = ?root_node.summary.block_presence,
            "Local snapshot created"
        );

        Ok(())
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
struct Key {
    layer: u8,
    path: [u8; INNER_LAYER_COUNT],
}

impl Key {
    const ROOT: Self = Self {
        layer: 0,
        path: [0; INNER_LAYER_COUNT],
    };

    fn child(mut self, bucket: u8) -> Self {
        self.path[self.layer as usize] = bucket;
        self.layer += 1;
        self
    }

    fn parent_and_bucket(mut self) -> (Self, u8) {
        self.layer = self.layer.checked_sub(1).expect("root key has no parent");
        let bucket = self.path[self.layer as usize];
        self.path[self.layer as usize] = 0;

        (self, bucket)
    }

    // Range of Keys that corresponds to all the nodes at the given layer.
    fn range(layer: usize) -> Range<Self> {
        let a = Key {
            layer: layer as u8,
            path: [0; INNER_LAYER_COUNT],
        };
        let b = Key {
            layer: layer as u8 + 1,
            path: [0; INNER_LAYER_COUNT],
        };

        a..b
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{:?}", &self.path[..self.layer as usize])
    }
}

fn empty_hash(layer: usize) -> Hash {
    if layer < INNER_LAYER_COUNT - 1 {
        *EMPTY_INNER_HASH
    } else {
        *EMPTY_LEAF_HASH
    }
}
