use crate::{
    crypto::{Hash, sign::PublicKey},
    error::{Error, Result},
    protocol::RootNode,
};
use ouisync_macros::api;
use serde::{Deserialize, Serialize};

/// Format version of the token.
const VERSION: u8 = 1;
const ENTRY_SIZE: usize = PublicKey::SIZE + Hash::SIZE;

/// Identifies a set of snapshots, one per branch, to read a repository from. Reading at a joint
/// snapshot (see [Repository::open_directory_at](crate::Repository::open_directory_at)) gives a
/// consistent view of the repository even when it's changing in the meantime, and never falls
/// back to older snapshots when some blocks are missing: such reads fail instead.
///
/// It's an opaque token. Equal tokens identify the same snapshots.
#[derive(Clone, Eq, PartialEq, Debug, Serialize, Deserialize)]
#[serde(transparent)]
#[api(repr(Bytes))]
pub struct JointSnapshot(#[serde(with = "serde_bytes")] Vec<u8>);

impl JointSnapshot {
    /// The token is the format version followed by the writer id and the root node hash of each
    /// snapshot, sorted by writer id.
    ///
    /// Note that (writer id, hash) doesn't always identify a single root node: a branch can have
    /// several root nodes with the same hash but different version vectors (see migration v7).
    /// They have the same content though, which is all the token needs to identify.
    ///
    /// Alternatives considered:
    ///
    /// - The `snapshot_id` of each root node. It's smaller and identifies a single root node, but
    ///   the ids are not `AUTOINCREMENT`, so the id of a removed root node can be reused by a new
    ///   one, possibly of another branch, and an outdated token would then silently resolve to a
    ///   different snapshot instead of failing. (`snapshot_id`, hash) pairs would avoid that, at 36
    ///   instead of 64 bytes per branch. Either way, the token would only be meaningful to the
    ///   local database.
    /// - Only the hash of each root node. It's smaller, but branches with the same blobs have the
    ///   same index tree and so the same hash (e.g. right after a merge), so resolving the token
    ///   would have to match the hashes to distinct branches, and could pick different branches
    ///   each time.
    pub(crate) fn new(root_nodes: &[RootNode]) -> Self {
        let mut entries: Vec<_> = root_nodes
            .iter()
            .map(|node| (node.proof.writer_id, node.proof.hash))
            .collect();
        entries.sort();

        let mut token = Vec::with_capacity(1 + entries.len() * ENTRY_SIZE);
        token.push(VERSION);

        for (writer_id, hash) in entries {
            token.extend_from_slice(writer_id.as_ref());
            token.extend_from_slice(hash.as_ref());
        }

        Self(token)
    }

    /// Returns the (writer id, root node hash) of each snapshot. Fails with
    /// [Error::InvalidArgument] if the token is malformed.
    pub(crate) fn entries(&self) -> Result<Vec<(PublicKey, Hash)>> {
        let (version, entries) = self.0.split_first().ok_or(Error::InvalidArgument)?;

        if *version != VERSION || !entries.len().is_multiple_of(ENTRY_SIZE) {
            return Err(Error::InvalidArgument);
        }

        let (entries, _) = entries.as_chunks::<ENTRY_SIZE>();

        entries
            .iter()
            .map(|entry| {
                let (writer_id, hash) = entry.split_at(PublicKey::SIZE);
                Ok((
                    PublicKey::try_from(writer_id).map_err(|_| Error::InvalidArgument)?,
                    Hash::try_from(hash).map_err(|_| Error::InvalidArgument)?,
                ))
            })
            .collect()
    }
}

impl From<Vec<u8>> for JointSnapshot {
    fn from(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl AsRef<[u8]> for JointSnapshot {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}
