use crate::{
    access_control::AccessKeys,
    blob::lock::{BranchLocker, Locker},
    crypto::Hash,
    crypto::sign::PublicKey,
    debug::DebugPrinter,
    directory::{Directory, DirectoryFallback, DirectoryLocking, EntryRef},
    error::{Error, Result},
    event::{EventScope, EventSender, Payload},
    file::File,
    path,
    protocol::{BlockId, Locator, Proof, RootNode, RootNodeFilter, SingleBlockPresence},
    store::{self, ReadTransaction, Reader, Store},
    version_vector::VersionVector,
};
use camino::{Utf8Component, Utf8Path};
use std::sync::Arc;

#[derive(Clone)]
pub struct Branch {
    id: PublicKey,
    store: Store,
    keys: AccessKeys,
    shared: BranchShared,
    event_tx: EventSender,
    /// Snapshot this branch is pinned to, if any. A pinned branch reads only from that snapshot
    /// and is read-only.
    pinned: Option<Arc<RootNode>>,
}

impl Branch {
    pub(crate) fn new(
        id: PublicKey,
        store: Store,
        keys: AccessKeys,
        shared: BranchShared,
        event_tx: EventSender,
    ) -> Self {
        Self {
            id,
            store,
            keys,
            shared,
            event_tx,
            pinned: None,
        }
    }

    /// Returns a read-only copy of this branch which reads only from the given snapshot of it,
    /// instead of from the latest one.
    pub(crate) fn pinned(&self, root_node: RootNode) -> Self {
        assert_eq!(root_node.proof.writer_id, self.id);

        Self {
            keys: self.keys.clone().read_only(),
            pinned: Some(Arc::new(root_node)),
            ..self.clone()
        }
    }

    pub(crate) fn is_pinned(&self) -> bool {
        self.pinned.is_some()
    }

    /// Returns the root node of the snapshot to read the content of this branch from: the pinned
    /// one if this branch is pinned, otherwise the latest approved one.
    pub(crate) async fn root_node(&self, reader: &mut Reader) -> Result<RootNode, store::Error> {
        match &self.pinned {
            Some(root_node) => Ok(root_node.as_ref().clone()),
            None => {
                reader
                    .load_latest_approved_root_node_unpinned(&self.id, RootNodeFilter::Any)
                    .await
            }
        }
    }

    /// Finds the block id corresponding to the given locator in the snapshot returned by
    /// [Self::root_node].
    pub(crate) async fn find_block(
        &self,
        tx: &mut ReadTransaction,
        encoded_locator: &Hash,
    ) -> Result<(BlockId, SingleBlockPresence), store::Error> {
        match &self.pinned {
            Some(root_node) => tx.find_block_at(root_node, encoded_locator).await,
            None => tx.find_block_unpinned(&self.id, encoded_locator).await,
        }
    }

    /// Binds the given event scope to this branch. Any event from this branch or any objects
    /// belonging to it (files, directories) will be sent with this scope.
    pub(crate) fn with_event_scope(self, event_scope: EventScope) -> Self {
        Self {
            event_tx: self.event_tx.with_scope(event_scope),
            ..self
        }
    }

    pub fn id(&self) -> &PublicKey {
        &self.id
    }

    pub(crate) fn store(&self) -> &Store {
        &self.store
    }

    pub async fn version_vector(&self) -> Result<VersionVector> {
        match self.proof().await {
            Ok(proof) => Ok(proof.into_version_vector()),
            Err(Error::Store(store::Error::BranchNotFound)) => Ok(VersionVector::new()),
            Err(error) => Err(error),
        }
    }

    pub(crate) async fn proof(&self) -> Result<Proof> {
        let mut reader = self.store.acquire_read().await?;
        Ok(self.root_node(&mut reader).await?.proof)
    }

    pub(crate) fn keys(&self) -> &AccessKeys {
        &self.keys
    }

    pub(crate) async fn open_root(
        &self,
        locking: DirectoryLocking,
        fallback: DirectoryFallback,
    ) -> Result<Directory> {
        Directory::open_root(self.clone(), locking, fallback).await
    }

    pub(crate) async fn open_or_create_root(&self) -> Result<Directory> {
        Directory::open_or_create_root(self.clone(), 1).await
    }

    /// Ensures that the directory at the specified path exists including all its ancestors.
    /// Note: non-normalized paths (i.e. containing "..") or Windows-style drive prefixes
    /// (e.g. "C:") are not supported.
    pub(crate) async fn ensure_directory_exists(&self, path: &Utf8Path) -> Result<Directory> {
        let mut curr = self.open_or_create_root().await?;

        for component in path.components() {
            match component {
                Utf8Component::RootDir | Utf8Component::CurDir => (),
                Utf8Component::Normal(name) => {
                    let next = match curr.lookup(name) {
                        Ok(EntryRef::Directory(entry)) => {
                            Some(entry.open(DirectoryFallback::Disabled).await?)
                        }
                        Ok(EntryRef::File(_)) => return Err(Error::EntryIsFile),
                        Ok(EntryRef::Tombstone(_)) | Err(Error::EntryNotFound) => None,
                        Err(error) => return Err(error),
                    };

                    let next = if let Some(next) = next {
                        next
                    } else {
                        curr.create_directory(name.to_string()).await?
                    };

                    curr = next;
                }
                Utf8Component::Prefix(_) | Utf8Component::ParentDir => {
                    return Err(Error::OperationNotSupported);
                }
            }
        }

        Ok(curr)
    }

    pub(crate) async fn ensure_file_exists(&self, path: &Utf8Path) -> Result<File> {
        let (parent, name) = path::decompose(path).ok_or(Error::EntryIsDirectory)?;
        self.ensure_directory_exists(parent)
            .await?
            .create_file(name.to_string())
            .await
    }

    pub(crate) async fn root_block_id(&self) -> Result<BlockId> {
        let mut tx = self.store.begin_read().await?;
        let (block_id, _) = self
            .find_block(&mut tx, &Locator::ROOT.encode(self.keys().read()))
            .await?;

        Ok(block_id)
    }

    pub(crate) fn locker(&self) -> BranchLocker {
        self.shared.locker.branch(*self.id())
    }

    pub(crate) fn notify(&self) -> BranchEventSender {
        BranchEventSender {
            event_tx: self.event_tx.clone(),
            branch_id: *self.id(),
        }
    }

    pub async fn debug_print(&self, print: DebugPrinter) {
        match self
            .open_root(DirectoryLocking::Disabled, DirectoryFallback::Disabled)
            .await
        {
            Ok(root) => root.debug_print(print).await,
            Err(error) => print.display(&format_args!("failed to open root directory: {error:?}")),
        }
    }

    #[cfg(test)]
    pub(crate) fn reopen(self, keys: AccessKeys) -> Self {
        Self { keys, ..self }
    }

    /// Clones (the latest snapshot of) this branch into another branch and returns that branch.
    #[cfg(test)]
    pub(crate) async fn clone_into(&self, dst_id: PublicKey) -> Result<Self> {
        let mut tx = self.store().begin_write().await?;

        match tx
            .load_latest_approved_root_node_unpinned(self.id(), RootNodeFilter::Any)
            .await
        {
            Ok(node) => {
                tx.clone_root_node_into(
                    node,
                    dst_id,
                    self.keys().write().ok_or(Error::PermissionDenied)?,
                )
                .await?;
            }
            Err(store::Error::BranchNotFound) => (),
            Err(error) => return Err(error.into()),
        }

        tx.commit().await?;

        Ok(Self {
            id: dst_id,
            ..self.clone()
        })
    }
}

/// State shared among all branches.
#[derive(Clone)]
pub(crate) struct BranchShared {
    pub locker: Locker,
}

impl BranchShared {
    pub fn new() -> Self {
        Self {
            locker: Locker::new(),
        }
    }
}

/// Sender to send event notification for the given branch.
#[derive(Clone)]
pub(crate) struct BranchEventSender {
    event_tx: EventSender,
    branch_id: PublicKey,
}

impl BranchEventSender {
    pub fn send(&self) {
        self.event_tx
            .send(Payload::SnapshotApproved(self.branch_id));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{access_control::WriteSecrets, blob::BlobId, db, event::EventSender};
    use assert_matches::assert_matches;
    use tempfile::TempDir;

    #[tokio::test]
    async fn ensure_root_directory_exists() {
        let (_base_dir, branch) = setup().await;
        let dir = branch.ensure_directory_exists("/".into()).await.unwrap();
        assert_eq!(dir.blob_id(), &BlobId::ROOT);
    }

    #[tokio::test]
    async fn ensure_subdirectory_exists() {
        let (_base_dir, branch) = setup().await;

        let mut root = branch.open_or_create_root().await.unwrap();

        branch
            .ensure_directory_exists(Utf8Path::new("/dir"))
            .await
            .unwrap();

        root.refresh().await.unwrap();
        let _ = root.lookup("dir").unwrap();
    }

    #[tokio::test]
    async fn attempt_to_modify_file_on_read_only_branch() {
        let (_base_dir, branch) = setup().await;

        let mut file = branch
            .open_or_create_root()
            .await
            .unwrap()
            .create_file("test.txt".into())
            .await
            .unwrap();
        file.write_all(b"foo").await.unwrap();
        file.flush().await.unwrap();
        drop(file);

        let keys = branch.keys().clone().read_only();
        let branch = branch.reopen(keys);

        let mut file = branch
            .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
            .await
            .unwrap()
            .lookup("test.txt")
            .unwrap()
            .file()
            .unwrap()
            .open()
            .await
            .unwrap();

        file.truncate(0).unwrap();
        assert_matches!(file.flush().await, Err(Error::PermissionDenied));

        file.write_all(b"bar").await.unwrap();
        assert_matches!(file.flush().await, Err(Error::PermissionDenied));
    }

    async fn setup() -> (TempDir, Branch) {
        let (base_dir, pool) = db::create_temp().await.unwrap();

        let writer_id = PublicKey::random();
        let secrets = WriteSecrets::random();
        let event_tx = EventSender::new(1);

        let store = Store::new(pool);
        let shared = BranchShared::new();
        let branch = Branch::new(writer_id, store, secrets.into(), shared, event_tx);

        (base_dir, branch)
    }
}
