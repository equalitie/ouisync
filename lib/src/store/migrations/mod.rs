//! Data migrations.
//!
//! There are two independent migration tracks, each with its own version:
//!
//! - [`write`]: migrations that require write access (e.g., because they re-sign the snapshots).
//!   Applied only when the repository is opened in write mode.
//! - [`blind`]: migrations that don't require any secrets. Applied in every access mode (blind,
//!   read and write).

pub(super) mod blind;
pub(super) mod write;

use super::{Store, WriteTransaction, error::Error};
use crate::{
    db,
    repository::{data_blind_version, data_write_version},
};

/// Latest version of the data migrations that require write access.
pub const DATA_WRITE_VERSION: u64 = 1;

/// Latest version of the data migrations that don't require write access.
pub const DATA_BLIND_VERSION: u64 = 1;

/// Migration track. Each track has its own version and its migrations are applied independently
/// of the other track.
#[derive(Clone, Copy)]
enum Track {
    /// Migrations that require write access.
    Write,
    /// Migrations that don't require write access (applied in every access mode).
    Blind,
}

impl Track {
    async fn get(self, conn: &mut db::Connection) -> Result<u64, Error> {
        match self {
            Self::Write => data_write_version::get(conn).await,
            Self::Blind => data_blind_version::get(conn).await,
        }
    }

    async fn set(self, tx: &mut db::WriteTransaction, value: u64) -> Result<(), Error> {
        match self {
            Self::Write => data_write_version::set(tx, value).await,
            Self::Blind => data_blind_version::set(tx, value).await,
        }
    }
}

async fn begin(
    store: &Store,
    track: Track,
    dst_version: u64,
) -> Result<Option<WriteTransaction>, Error> {
    let mut tx = store.begin_write().await?;

    let src_version = track.get(tx.db()).await?;
    if src_version >= dst_version {
        return Ok(None);
    }

    assert_eq!(
        dst_version,
        src_version + 1,
        "migrations must be applied in order"
    );

    // Bumping the data version before running the migration. This is OK because if the migration
    // fails, it gets rolled back.
    track.set(tx.db(), dst_version).await?;

    Ok(Some(tx))
}
