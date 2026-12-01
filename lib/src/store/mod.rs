mod block;
mod block_expiration_tracker;
mod block_id_cache;
mod block_ids;
mod changeset;
mod client;
mod error;
mod index;
mod inner_node;
mod leaf_node;
mod migrations;
mod misc;
mod patch;
mod quota;
mod root_node;

#[cfg(test)]
mod test_utils;
#[cfg(test)]
mod tests;

pub use error::Error;
pub use migrations::{DATA_BLIND_VERSION, DATA_WRITE_VERSION};

pub(crate) use {
    block_ids::BlockIdsPage,
    changeset::Changeset,
    client::{ClientReader, ClientReaderMut, ClientWriter},
};

#[cfg(test)]
pub(crate) use test_utils::SnapshotWriter;

use self::{
    block_expiration_tracker::BlockExpirationTracker,
    block_id_cache::{BlockIdCache, LookupError},
};
use crate::{
    block_tracker::BlockTracker as BlockDownloadTracker,
    crypto::{
        Hash,
        sign::{Keypair, PublicKey},
    },
    db,
    debug::DebugPrinter,
    progress::Progress,
    protocol::{
        BlockContent, BlockId, BlockNonce, InnerNodes, LeafNodes, NodeState, RootNode,
        RootNodeFilter, SingleBlockPresence,
    },
    sync::broadcast_hash_set,
    version_vector::VersionVector,
};
use futures_util::{Stream, TryStreamExt, future};
use std::{
    borrow::Cow,
    ops::{Deref, DerefMut},
    path::Path,
    slice,
    sync::{Arc, RwLock},
    time::{Duration, SystemTime},
};

/// Data store
#[derive(Clone)]
pub(crate) struct Store {
    db: db::Pool,
    block_id_cache: BlockIdCache,
    pub client_reload_index_tx: broadcast_hash_set::Sender<PublicKey>,
    block_expiration_tracker: Arc<RwLock<Option<Arc<BlockExpirationTracker>>>>,
}

impl Store {
    pub fn new(db: db::Pool) -> Self {
        let client_reload_index_tx = broadcast_hash_set::channel().0;

        Self {
            db,
            block_id_cache: BlockIdCache::new(),
            client_reload_index_tx,
            block_expiration_tracker: Arc::new(RwLock::new(None)),
        }
    }

    /// Returns path to the underlying database file
    pub fn path(&self) -> &Path {
        self.db.store_path()
    }

    /// Runs data migrations. Does nothing if already at the latest version.
    pub async fn migrate_data_write(
        &self,
        this_writer_id: PublicKey,
        write_keys: &Keypair,
    ) -> Result<(), Error> {
        migrations::write::run(self, this_writer_id, write_keys).await
    }

    /// Runs data migrations that don't require write access, so they are applied in every access
    /// mode (blind, read and write). Does nothing if already at the latest version.
    pub async fn migrate_data_blind(&self) -> Result<(), Error> {
        migrations::blind::run(self).await
    }

    /// Check data integrity
    pub async fn check_integrity(&self) -> Result<bool, Error> {
        misc::check_integrity(self.acquire_read().await?.db()).await
    }

    pub fn set_block_expiration(
        &self,
        expiration: Option<Duration>,
        block_download_tracker: BlockDownloadTracker,
    ) -> Result<(), Error> {
        let mut tracker_lock = self.block_expiration_tracker.write().unwrap();

        if let Some(tracker) = &*tracker_lock {
            if let Some(expiration) = expiration {
                tracker.set_block_expiration(expiration);
            }
            return Ok(());
        }

        let Some(expiration) = expiration else {
            // Tracker is `None` so we're good.
            return Ok(());
        };

        let tracker = BlockExpirationTracker::enable_expiration(
            self.db.clone(),
            expiration,
            block_download_tracker,
            self.client_reload_index_tx.clone(),
        )?;

        *tracker_lock = Some(Arc::new(tracker));

        Ok(())
    }

    pub fn block_expiration(&self) -> Option<Duration> {
        self.block_expiration_tracker
            .read()
            .unwrap()
            .as_ref()
            .map(|tracker| tracker.block_expiration())
    }

    pub fn last_block_expiration_time(&self) -> Option<SystemTime> {
        self.block_expiration_tracker
            .read()
            .unwrap()
            .as_ref()
            .and_then(|tracker| tracker.last_block_expiration_time())
    }

    #[cfg(test)]
    pub fn block_expiration_tracker(&self) -> Option<Arc<BlockExpirationTracker>> {
        self.block_expiration_tracker
            .read()
            .unwrap()
            .as_ref()
            .cloned()
    }

    /// Export the whole repository db to the given file.
    pub async fn export(&self, dst: &Path) -> Result<(), Error> {
        misc::export(&mut *self.db.acquire().await?, dst).await
    }

    /// Acquires a `Reader`
    #[track_caller]
    pub fn acquire_read(&self) -> impl Future<Output = Result<Reader, Error>> + '_ {
        let conn = self.db.acquire();

        async move {
            Ok(Reader {
                inner: Handle::Connection(conn.await?),
                block_id_cache: self.block_id_cache.clone(),
                block_expiration_tracker: self.block_expiration_tracker.read().unwrap().clone(),
            })
        }
    }

    /// Begins a `ReadTransaction`
    #[track_caller]
    pub fn begin_read(&self) -> impl Future<Output = Result<ReadTransaction, Error>> + '_ {
        let tx = self.db.begin_read();

        async move {
            Ok(ReadTransaction {
                inner: Reader {
                    inner: Handle::ReadTransaction(tx.await?),
                    block_id_cache: self.block_id_cache.clone(),
                    block_expiration_tracker: self.block_expiration_tracker.read().unwrap().clone(),
                },
            })
        }
    }

    /// Begins a `WriteTransaction`
    #[track_caller]
    pub fn begin_write(&self) -> impl Future<Output = Result<WriteTransaction, Error>> + '_ {
        let tx = self.db.begin_write();

        async move {
            Ok(WriteTransaction {
                inner: ReadTransaction {
                    inner: Reader {
                        inner: Handle::WriteTransaction(tx.await?),
                        block_id_cache: self.block_id_cache.clone(),
                        block_expiration_tracker: self
                            .block_expiration_tracker
                            .read()
                            .unwrap()
                            .clone(),
                    },
                },
                untrack_blocks: None,
            })
        }
    }

    #[track_caller]
    pub fn begin_client_read(&self) -> impl Future<Output = Result<ClientReader, Error>> + '_ {
        let tx = self.db().begin_read();

        async move { ClientReader::begin(tx.await?).await }
    }

    #[track_caller]
    pub fn begin_client_write(&self) -> impl Future<Output = Result<ClientWriter, Error>> + '_ {
        let tx = self.db().begin_write();
        let block_expiration_tracker = self.block_expiration_tracker.read().unwrap().clone();

        async move {
            ClientWriter::begin(
                tx.await?,
                self.block_id_cache.clone(),
                block_expiration_tracker,
            )
            .await
        }
    }

    pub async fn count_blocks(&self) -> Result<u64, Error> {
        self.acquire_read().await?.count_blocks().await
    }

    /// Retrieve the syncing progress of this repository (number of present blocks / number of all
    /// blocks)
    pub async fn sync_progress(&self) -> Result<Progress, Error> {
        let mut reader = self.acquire_read().await?;

        let total = reader.count_block_ids().await?;
        let present = reader.count_blocks().await?;

        Ok(Progress {
            value: present,
            total,
        })
    }

    /// Remove outdated older snapshots.
    ///
    /// This preserves older snapshots that can be used as fallback for the latest snapshot and only
    /// removes those that can't. This also preserves all older snapshots that have the same
    /// version vector as the latest one (that is, when the latest snapshot is a draft).
    ///
    /// Returns whether any snapshot was removed.
    pub async fn remove_outdated_snapshots(&self, root_node: &RootNode) -> Result<bool, Error> {
        let mut changed = false;

        // First remove all incomplete snapshots as they can never serve as fallback.
        let mut tx = self.begin_write().await?;
        if root_node::remove_older_incomplete(tx.db(), root_node).await? {
            changed = true;
        }
        tx.commit().await?;

        let mut reader = self.acquire_read().await?;

        // Then remove those snapshots that can't serve as fallback for the current one.
        let mut new = Cow::Borrowed(root_node);

        while let Some(old) = reader.load_prev_approved_root_node(&new).await? {
            if old.proof.version_vector == new.proof.version_vector {
                // `new` is a draft and so we can't remove `old`. Try the previous snapshot.
                tracing::trace!(
                    branch_id = ?old.proof.writer_id,
                    hash = ?old.proof.hash,
                    vv = ?old.proof.version_vector,
                    "outdated snapshot not removed - draft"
                );

                new = Cow::Owned(old);
                continue;
            }

            if root_node::check_fallback(reader.db(), &old, &new).await? {
                // `old` can serve as fallback for `self` and so we can't prune it yet. Try the
                // previous snapshot.
                tracing::trace!(
                    branch_id = ?old.proof.writer_id,
                    hash = ?old.proof.hash,
                    vv = ?old.proof.version_vector,
                    "outdated snapshot not removed - possible fallback"
                );

                new = Cow::Owned(old);
                continue;
            }

            // `old` can't serve as fallback for `self` and so we can safely remove it
            let mut tx = self.begin_write().await?;
            root_node::remove(tx.db(), &old).await?;
            tx.commit().await?;

            tracing::trace!(
                branch_id = ?old.proof.writer_id,
                hash = ?old.proof.hash,
                vv = ?old.proof.version_vector,
                "outdated snapshot removed"
            );

            changed = true;
        }

        Ok(changed)
    }

    /// Returns all block ids referenced from complete snapshots. The result is paginated (with
    /// `page_size` entries per page) to avoid loading too many items into memory.
    pub fn block_ids(&self, page_size: u32) -> BlockIdsPage {
        BlockIdsPage::new(self.db.clone(), page_size)
    }

    pub async fn debug_print_root_node(&self, printer: DebugPrinter) {
        match self.acquire_read().await {
            Ok(mut reader) => root_node::debug_print(reader.db(), printer).await,
            Err(error) => printer.display(&format!("Failed to acquire reader {error:?}")),
        }
    }

    /// Closes the store. Waits until all `Reader`s and `{Read|Write}Transactions` obtained from
    /// this store are dropped.
    pub async fn close(&self) -> Result<(), Error> {
        Ok(self.db.close().await?)
    }

    /// Access the underlying database pool.
    /// TODO: make this non-public when the store extraction is complete.
    pub fn db(&self) -> &db::Pool {
        &self.db
    }
}

/// Read-only operations. This is an up-to-date view of the data.
pub(crate) struct Reader {
    inner: Handle,
    block_id_cache: BlockIdCache,
    block_expiration_tracker: Option<Arc<BlockExpirationTracker>>,
}

impl Reader {
    /// Reads a block from the store into a buffer.
    ///
    /// # Panics
    ///
    /// Panics if `buffer` length is less than [`BLOCK_SIZE`].
    pub async fn read_block(
        &mut self,
        id: &BlockId,
        content: &mut BlockContent,
    ) -> Result<BlockNonce, Error> {
        let result = block::read(self.db(), id, content).await;

        if let Some(expiration_tracker) = &self.block_expiration_tracker {
            let is_missing = matches!(result, Err(Error::BlockNotFound));
            expiration_tracker.handle_block_update(id, is_missing);
        }

        result
    }

    /// Checks whether the block exists in the store.
    #[cfg(test)]
    pub async fn block_exists(&mut self, id: &BlockId) -> Result<bool, Error> {
        block::exists(self.db(), id).await
    }

    /// Returns the total number of blocks in the store.
    pub async fn count_blocks(&mut self) -> Result<u64, Error> {
        block::count(self.db()).await
    }

    /// Returns the number of distinct block ids referenced in the index.
    pub async fn count_block_ids(&mut self) -> Result<u64, Error> {
        leaf_node::count_block_ids(self.db()).await
    }

    #[cfg(test)]
    pub async fn count_leaf_nodes_in_branch(
        &mut self,
        branch_id: &PublicKey,
    ) -> Result<usize, Error> {
        let root_hash = self
            .load_latest_approved_root_node_unpinned(branch_id, RootNodeFilter::Any)
            .await?
            .proof
            .hash;
        leaf_node::count_in(self.db(), 0, slice::from_ref(&root_hash)).await
    }

    /// Load the latest approved root node of the given branch.
    ///
    /// Note this ignores any snapshot the branch might be pinned to. Code reading the content of a
    /// branch should use `Branch::root_node` instead.
    pub async fn load_latest_approved_root_node_unpinned(
        &mut self,
        branch_id: &PublicKey,
        filter: RootNodeFilter,
    ) -> Result<RootNode, Error> {
        // TODO: use only one query that returns stream of approved nodes ordered from the latest to the oldest.

        let node = root_node::load_latest_approved(self.db(), branch_id).await?;

        match filter {
            RootNodeFilter::Any => Ok(node),
            RootNodeFilter::Published => {
                let mut new = node;

                while let Some(old) = self.load_prev_approved_root_node(&new).await? {
                    if new.proof.version_vector > old.proof.version_vector {
                        break;
                    } else {
                        new = old;
                    }
                }

                Ok(new)
            }
        }
    }

    /// Loads the approved root node of the given branch with the given hash, if it (still) exists.
    pub async fn load_approved_root_node_by_hash(
        &mut self,
        writer_id: &PublicKey,
        hash: &Hash,
    ) -> Result<Option<RootNode>, Error> {
        root_node::load_all_by_hash(self.db(), hash)
            .try_filter(|node| {
                future::ready(
                    node.proof.writer_id == *writer_id && node.summary.state == NodeState::Approved,
                )
            })
            .try_next()
            .await
    }

    pub async fn load_prev_approved_root_node(
        &mut self,
        node: &RootNode,
    ) -> Result<Option<RootNode>, Error> {
        root_node::load_prev_approved(self.db(), node).await
    }

    pub fn load_writer_ids(&mut self) -> impl Stream<Item = Result<PublicKey, Error>> + '_ {
        root_node::load_writer_ids(self.db())
    }

    pub fn load_latest_root_nodes(&mut self) -> impl Stream<Item = Result<RootNode, Error>> + '_ {
        root_node::load_all_latest(self.db())
    }

    pub fn load_latest_approved_root_nodes(
        &mut self,
    ) -> impl Stream<Item = Result<RootNode, Error>> + '_ {
        root_node::load_all_latest_approved(self.db())
    }

    #[cfg(test)]
    pub fn load_root_nodes_by_writer<'a>(
        &'a mut self,
        writer_id: &'a PublicKey,
    ) -> impl Stream<Item = Result<RootNode, Error>> + 'a {
        root_node::load_all_by_writer(self.db(), writer_id)
    }

    pub async fn load_inner_nodes(&mut self, parent_hash: &Hash) -> Result<InnerNodes, Error> {
        inner_node::load_children(self.db(), slice::from_ref(parent_hash))
            .await
            .map(|node_sets| node_sets.into_values().next().unwrap_or_default())
    }

    pub async fn load_leaf_nodes(&mut self, parent_hash: &Hash) -> Result<LeafNodes, Error> {
        leaf_node::load_children(self.db(), slice::from_ref(parent_hash))
            .await
            .map(|node_sets| node_sets.into_values().next().unwrap_or_default())
    }

    pub fn load_locators<'a>(
        &'a mut self,
        block_id: &'a BlockId,
    ) -> impl Stream<Item = Result<Hash, Error>> + 'a {
        leaf_node::load_locators(self.db(), block_id)
    }

    /// Get version vector bump from the latest approved root node in the given branch.
    ///
    /// See also [`RootNode::version_vector_bump()`].
    pub(crate) async fn version_vector_bump(
        &mut self,
        writer_id: &PublicKey,
    ) -> Result<VersionVector, Error> {
        match self
            .load_latest_approved_root_node_unpinned(writer_id, RootNodeFilter::Any)
            .await
        {
            Ok(node) => Ok(node.version_vector_bump()),
            Err(Error::BranchNotFound) => Ok(VersionVector::single(*writer_id, 1)),
            Err(error) => Err(error),
        }
    }

    // Access the underlying database connection.
    // TODO: Make this private, but first we need to move the `metadata` module to `store`.
    pub(crate) fn db(&mut self) -> &mut db::Connection {
        &mut self.inner
    }
}

/// Read-only transaction. This is a snapshot of the data at the time the transaction was
/// acquired.
pub(crate) struct ReadTransaction {
    inner: Reader,
}

impl ReadTransaction {
    /// Finds the block id corresponding to the given locator in the latest snapshot of the given
    /// branch.
    ///
    /// Note this ignores any snapshot the branch might be pinned to. Code reading the content of a
    /// branch should use `find_block_at` with `Branch::root_node` instead.
    pub async fn find_block_unpinned(
        &mut self,
        branch_id: &PublicKey,
        encoded_locator: &Hash,
    ) -> Result<(BlockId, SingleBlockPresence), Error> {
        let root_node = self
            .load_latest_approved_root_node_unpinned(branch_id, RootNodeFilter::Any)
            .await?;
        self.find_block_at(&root_node, encoded_locator).await
    }

    pub async fn find_block_at(
        &mut self,
        root_node: &RootNode,
        encoded_locator: &Hash,
    ) -> Result<(BlockId, SingleBlockPresence), Error> {
        loop {
            match self
                .inner
                .block_id_cache
                .lookup(&root_node.proof.hash, encoded_locator)
            {
                Ok(block_info) => return Ok(block_info),
                Err(LookupError::NotFound) => return Err(Error::LocatorNotFound),
                Err(LookupError::CacheMiss) => (),
            }

            let Reader {
                inner,
                block_id_cache,
                ..
            } = &mut self.inner;

            block_id_cache.load(inner, root_node).await?;
        }
    }
}

impl Deref for ReadTransaction {
    type Target = Reader;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ReadTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

pub(crate) struct WriteTransaction {
    inner: ReadTransaction,
    untrack_blocks: Option<block_expiration_tracker::UntrackTransaction>,
}

impl WriteTransaction {
    /// Removes the specified block from the store and marks it as missing in the index.
    pub async fn remove_block(&mut self, id: &BlockId) -> Result<(), Error> {
        let db = self.db();

        block::remove(db, id).await?;

        let parent_hashes: Vec<_> = leaf_node::set_missing(db, id).try_collect().await?;
        index::update_summaries(db, &parent_hashes).await?;

        let WriteTransaction {
            inner:
                ReadTransaction {
                    inner:
                        Reader {
                            block_expiration_tracker,
                            ..
                        },
                },
            untrack_blocks,
        } = self;

        if let Some(tracker) = block_expiration_tracker {
            let untrack_tx = untrack_blocks.get_or_insert_with(|| tracker.begin_untrack_blocks());
            untrack_tx.untrack(*id);
        }

        Ok(())
    }

    pub async fn remove_branch(&mut self, root_node: &RootNode) -> Result<(), Error> {
        root_node::remove_older(self.db(), root_node).await?;
        root_node::remove(self.db(), root_node).await?;

        Ok(())
    }

    #[cfg(test)]
    pub async fn clone_root_node_into(
        &mut self,
        src: RootNode,
        dst_writer_id: PublicKey,
        write_keys: &crate::crypto::sign::Keypair,
    ) -> Result<RootNode, Error> {
        use crate::protocol::Proof;

        let hash = src.proof.hash;
        let vv = src.proof.into_version_vector();
        let proof = Proof::new(dst_writer_id, vv, hash, write_keys);

        let (root_node, _) =
            root_node::create(self.db(), proof, src.summary, RootNodeFilter::Any).await?;

        Ok(root_node)
    }

    pub async fn commit(self) -> Result<(), Error> {
        let inner = self.inner.inner.inner.into_write();

        if let Some(untrack) = self.untrack_blocks {
            inner
                .commit_and_then(move || {
                    untrack.commit();
                })
                .await?
        } else {
            inner.commit().await?;
        }

        Ok(())
    }

    /// Commits the transaction and if (and only if) the commit completes successfully, runs the
    /// given closure.
    ///
    /// See `db::WriteTransaction::commit_and_then` for explanation why this is necessary.
    pub async fn commit_and_then<F, R>(self, f: F) -> Result<R, Error>
    where
        F: FnOnce() -> R + Send + 'static,
        R: Send + 'static,
    {
        let inner = self.inner.inner.inner.into_write();

        if let Some(untrack) = self.untrack_blocks {
            Ok(inner
                .commit_and_then(move || {
                    untrack.commit();
                    f()
                })
                .await?)
        } else {
            Ok(inner.commit_and_then(f).await?)
        }
    }

    // Access the underlying database transaction.
    fn db(&mut self) -> &mut db::WriteTransaction {
        self.inner.inner.inner.as_write()
    }
}

impl Deref for WriteTransaction {
    type Target = ReadTransaction;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for WriteTransaction {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

enum Handle {
    Connection(db::PoolConnection),
    ReadTransaction(db::ReadTransaction),
    WriteTransaction(db::WriteTransaction),
}

impl Handle {
    fn as_write(&mut self) -> &mut db::WriteTransaction {
        match self {
            Handle::WriteTransaction(tx) => tx,
            Handle::Connection(_) | Handle::ReadTransaction(_) => unreachable!(),
        }
    }

    fn into_write(self) -> db::WriteTransaction {
        match self {
            Handle::WriteTransaction(tx) => tx,
            Handle::Connection(_) | Handle::ReadTransaction(_) => unreachable!(),
        }
    }
}

impl Deref for Handle {
    type Target = db::Connection;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Connection(conn) => conn,
            Self::ReadTransaction(tx) => tx,
            Self::WriteTransaction(tx) => tx,
        }
    }
}

impl DerefMut for Handle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Connection(conn) => conn,
            Self::ReadTransaction(tx) => &mut *tx,
            Self::WriteTransaction(tx) => &mut *tx,
        }
    }
}
