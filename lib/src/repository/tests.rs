use super::*;
use crate::{
    LocalSecret, SetLocalSecret, WriteSecrets, blob, db,
    protocol::{BLOCK_NONCE_SIZE, BLOCK_SIZE, BlockId},
    test_utils,
};
use assert_matches::assert_matches;
use rand::RngExt;
use std::{io::SeekFrom, slice};
use tempfile::TempDir;
use tokio::{
    fs,
    sync::broadcast::Receiver,
    time::{self, Duration, timeout},
};
use tokio_stream::wrappers::ReadDirStream;
use tracing::instrument;

#[tokio::test]
async fn root_directory_always_exists() {
    let (_base_dir, repo) = setup().await;
    let _ = repo.open_directory("/").await.unwrap();
}

// Count leaf nodes in the index of the local branch.
async fn count_local_index_leaf_nodes(repo: &Repository) -> usize {
    let branch = repo.local_branch().unwrap();
    repo.shared
        .vault
        .store()
        .acquire_read()
        .await
        .unwrap()
        .count_leaf_nodes_in_branch(branch.id())
        .await
        .unwrap()
}

#[tokio::test]
async fn count_leaf_nodes_sanity_checks() {
    let (_base_dir, repo) = setup().await;

    let file_name = "test.txt";

    //------------------------------------------------------------------------
    // Create a small file in the root.

    let mut file = repo.create_file(file_name).await.unwrap();
    file.write_all(&random_bytes(BLOCK_SIZE - blob::HEADER_SIZE))
        .await
        .unwrap();
    file.flush().await.unwrap();

    // 2 = one for the root + one for the file.
    assert_eq!(count_local_index_leaf_nodes(&repo).await, 2);

    //------------------------------------------------------------------------
    // Make the file bigger to expand to two blocks

    file.write_all(&random_bytes(1)).await.unwrap();
    file.flush().await.unwrap();

    // 3 = one for the root + two for the file.
    assert_eq!(count_local_index_leaf_nodes(&repo).await, 3);

    //------------------------------------------------------------------------
    // Remove the file, we should end up with just one block for the root.

    drop(file);
    repo.remove_entry(file_name).await.unwrap();

    //------------------------------------------------------------------------
    // 1 = one for the root with a tombstone entry
    wait_for(&repo, || async {
        let actual = count_local_index_leaf_nodes(&repo).await;
        let expected = 1;

        tracing::trace!(actual, expected, "local leaf node count");

        actual == expected
    })
    .await;
}

#[tokio::test]
async fn merge_file() {
    let (_base_dir, repo) = setup().await;

    let local_branch = repo.local_branch().unwrap();
    let remote_id = PublicKey::random();
    tracing::info!(local_id = ?local_branch.id(), ?remote_id);

    create_remote_file(&repo, remote_id, "test.txt", b"hello").await;

    let remote_branch = repo.get_branch(remote_id).unwrap();
    let remote_vv = remote_branch.version_vector().await.unwrap();

    wait_for(&repo, || async {
        let local_vv = local_branch.version_vector().await.unwrap();
        local_vv >= remote_vv
    })
    .await;

    let content = async {
        repo.open_file_version("test.txt", local_branch.id())
            .await
            .unwrap()
            .read_to_end()
            .await
            .unwrap()
    }
    .instrument(tracing::info_span!("open"))
    .await;

    assert_eq!(content, b"hello");
}

#[tokio::test]
async fn recreate_previously_deleted_file() {
    let (_base_dir, repo) = setup().await;

    // Create file
    let mut file = repo.create_file("test.txt").await.unwrap();
    file.write_all(b"foo").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    // Read it back and check the content
    let content = read_file(&repo, "test.txt").await;
    assert_eq!(content, b"foo");

    // Delete it and assert it's gone
    repo.remove_entry("test.txt").await.unwrap();
    assert_matches!(repo.open_file("test.txt").await, Err(Error::EntryNotFound));

    // Create a file with the same name but different content
    let mut file = repo.create_file("test.txt").await.unwrap();
    file.write_all(b"bar").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    // Read it back and check the content
    let content = read_file(&repo, "test.txt").await;
    assert_eq!(content, b"bar");
}

#[tokio::test]
async fn recreate_previously_deleted_directory() {
    let (_base_dir, repo) = setup().await;

    // Create dir
    repo.create_directory("test").await.unwrap();

    // Check it exists
    assert_matches!(repo.open_directory("test").await, Ok(_));

    // Delete it and assert it's gone
    repo.remove_entry("test").await.unwrap();
    assert_matches!(repo.open_directory("test").await, Err(Error::EntryNotFound));

    // Create another directory with the same name
    repo.create_directory("test").await.unwrap();

    // Check it exists
    assert_matches!(repo.open_directory("test").await, Ok(_));
}

// This one used to deadlock
#[tokio::test]
async fn concurrent_read_and_create_dir() {
    let (_base_dir, repo) = setup().await;

    let path = "/dir";
    let repo = Arc::new(repo);

    // The deadlock here happened because the reader lock when opening the directory is acquired in
    // the opposite order to the writer lock acquired from flushing. I.e. the reader lock acquires
    // `/` and then `/dir`, but flushing acquires `/dir` first and then `/`.
    let create_dir = scoped_task::spawn({
        let repo = repo.clone();
        async move {
            repo.create_directory(path).await.unwrap();
        }
    });

    let open_dir = scoped_task::spawn({
        let repo = repo.clone();
        let mut rx = repo.subscribe();

        async move {
            if let Ok(dir) = repo.open_directory(path).await {
                dir.entries().count();
                return;
            }

            wait_for_notification(&mut rx).await;
        }
    });

    create_dir.await.unwrap();
    open_dir.await.unwrap();
}

#[tokio::test]
async fn concurrent_write_and_read_file() {
    let (_base_dir, repo) = setup().await;
    let repo = Arc::new(repo);

    let chunk_size = 1024;
    let chunk_count = 100;

    let write = scoped_task::spawn({
        let repo = repo.clone();

        async move {
            let mut file = repo.create_file("test.txt").await.unwrap();
            let mut buffer = vec![0; chunk_size];

            for _ in 0..chunk_count {
                rand::rng().fill(&mut buffer[..]);
                file.write_all(&buffer).await.unwrap();
            }

            file.flush().await.unwrap();
        }
        .instrument(tracing::info_span!("write"))
    });

    let read = scoped_task::spawn({
        let repo = repo.clone();
        let mut rx = repo.subscribe();

        async move {
            loop {
                match repo.open_file("test.txt").await {
                    Ok(file) => {
                        let actual_len = file.len();
                        let expected_len = (chunk_count * chunk_size) as u64;

                        if actual_len == expected_len {
                            break;
                        }
                    }
                    Err(Error::EntryNotFound) => (),
                    Err(error) => panic!("unexpected error: {error:?}"),
                };

                wait_for_notification(&mut rx).await;
            }
        }
        .instrument(tracing::info_span!("read"))
    });

    write.await.unwrap();
    read.await.unwrap();
}

#[tokio::test]
async fn append_to_file() {
    let (_base_dir, repo) = setup().await;

    let mut file = repo.create_file("foo.txt").await.unwrap();
    file.write_all(b"foo").await.unwrap();
    file.flush().await.unwrap();

    // Concurrent file writes are currently not allowed so we need to drop the file before opening
    // it again.
    drop(file);

    let mut file = repo.open_file("foo.txt").await.unwrap();
    file.seek(SeekFrom::End(0));
    file.write_all(b"bar").await.unwrap();
    file.flush().await.unwrap();

    let mut file = repo.open_file("foo.txt").await.unwrap();
    let content = file.read_to_end().await.unwrap();
    assert_eq!(content, b"foobar");
}

#[tokio::test]
async fn joint_snapshot_token() {
    let (_base_dir, repo) = setup().await;
    create_file_with_content(&repo, "foo.txt", b"foo").await;

    let snapshot = repo.joint_snapshot().await.unwrap();

    // Same token while nothing changes.
    assert_eq!(repo.joint_snapshot().await.unwrap(), snapshot);
    assert_matches!(repo.open_directory_at("/", &snapshot).await, Ok(_));

    // Any change gives a different token.
    create_file_with_content(&repo, "bar.txt", b"bar").await;
    assert_ne!(repo.joint_snapshot().await.unwrap(), snapshot);

    // The local branch keeps only its latest snapshot, so the old one is gone.
    assert_matches!(
        repo.open_directory_at("/", &snapshot).await,
        Err(Error::SnapshotNotFound)
    );
}

#[tokio::test]
async fn invalid_joint_snapshot_token() {
    let (_base_dir, repo) = setup().await;
    create_file_with_content(&repo, "foo.txt", b"foo").await;

    let token = repo.joint_snapshot().await.unwrap().as_ref().to_vec();

    assert_matches!(
        repo.open_directory_at("/", &JointSnapshot::from(vec![]))
            .await,
        Err(Error::InvalidArgument)
    );
    assert_matches!(
        repo.open_directory_at("/", &JointSnapshot::from(token[..token.len() - 1].to_vec()))
            .await,
        Err(Error::InvalidArgument)
    );

    // Well formed, but no such snapshot.
    let mut unknown = token.clone();
    let last = unknown.len() - 1;
    unknown[last] ^= 0xff;
    assert_matches!(
        repo.open_directory_at("/", &JointSnapshot::from(unknown))
            .await,
        Err(Error::SnapshotNotFound)
    );
}

#[tokio::test]
async fn read_at_joint_snapshot() {
    let (_base_dir, repo) = setup().await;
    create_file_with_content(&repo, "dir/foo.txt", b"foo").await;

    let snapshot = repo.joint_snapshot().await.unwrap();

    let dir = repo.open_directory_at("dir", &snapshot).await.unwrap();
    let names: Vec<_> = dir.entries().map(|entry| entry.name().to_owned()).collect();
    assert_eq!(names, ["foo.txt"]);

    let mut file = repo.open_file_at("dir/foo.txt", &snapshot).await.unwrap();
    assert_eq!(file.read_to_end().await.unwrap(), b"foo");
}

// Reads at a joint snapshot must never silently read a newer snapshot. Here the snapshot is
// replaced, and the local branch keeps only its latest snapshot, so the old one is removed. Ouisync
// makes no guarantees about reading a removed snapshot, so each read may either fail or return the
// old content, but never the new one. The comments say which outcome is currently expected.
#[tokio::test]
async fn read_at_outdated_joint_snapshot() {
    let (_base_dir, repo) = setup().await;
    create_file_with_content(&repo, "foo.txt", b"old").await;

    let snapshot = repo.joint_snapshot().await.unwrap();
    let mut file_opened_before = repo.open_file_at("foo.txt", &snapshot).await.unwrap();
    let dir_opened_before = repo.open_directory_at("/", &snapshot).await.unwrap();

    let mut file = repo.open_file("foo.txt").await.unwrap();
    file.truncate(0).unwrap();
    file.write_all(b"new").await.unwrap();
    file.flush().await.unwrap();
    drop(file);
    create_file_with_content(&repo, "bar.txt", b"bar").await;

    // Expected: the token no longer resolves.
    match repo.open_file_at("foo.txt", &snapshot).await {
        Ok(mut file) => {
            if let Ok(content) = file.read_to_end().await {
                assert_eq!(content, b"old");
            }
        }
        Err(error) => assert_matches!(error, Error::SnapshotNotFound),
    }

    // Expected: success, because the file fits in one block, which was cached when it was opened.
    match file_opened_before.read_to_end().await {
        Ok(content) => assert_eq!(content, b"old"),
        Err(error) => assert_matches!(error, Error::Store(store::Error::LocatorNotFound)),
    }

    // Opening the file through a directory opened before the change has to look it up in the
    // pinned snapshot. Expected: failure, because the index nodes of that snapshot were removed.
    let entry = dir_opened_before.lookup_unique("foo.txt").unwrap();
    match entry.file().unwrap().open().await {
        Ok(mut file) => {
            if let Ok(content) = file.read_to_end().await {
                assert_eq!(content, b"old");
            }
        }
        Err(error) => assert_matches!(error, Error::Store(store::Error::LocatorNotFound)),
    }

    // Expected: the token no longer resolves.
    match repo.open_directory_at("/", &snapshot).await {
        Ok(dir) => {
            let names: Vec<_> = dir.entries().map(|entry| entry.name().to_owned()).collect();
            assert_eq!(names, ["foo.txt"]);
        }
        Err(error) => assert_matches!(error, Error::SnapshotNotFound),
    }
}

#[tokio::test]
async fn write_at_joint_snapshot_is_denied() {
    let (_base_dir, repo) = setup().await;
    create_file_with_content(&repo, "foo.txt", b"foo").await;

    let snapshot = repo.joint_snapshot().await.unwrap();
    let mut file = repo.open_file_at("foo.txt", &snapshot).await.unwrap();

    file.seek(SeekFrom::End(0));
    file.write_all(b"bar").await.unwrap();
    assert_matches!(file.flush().await, Err(Error::PermissionDenied));

    // Nor can its content be forked into the local branch to be written there.
    let mut file = repo.open_file_at("foo.txt", &snapshot).await.unwrap();
    assert_matches!(
        file.fork(repo.local_branch().unwrap()).await,
        Err(Error::PermissionDenied)
    );

    let mut file = repo.open_file("foo.txt").await.unwrap();
    assert_eq!(file.read_to_end().await.unwrap(), b"foo");
}

async fn create_file_with_content(repo: &Repository, path: &str, content: &[u8]) {
    let mut file = repo.create_file(path).await.unwrap();
    file.write_all(content).await.unwrap();
    file.flush().await.unwrap();
}

#[tokio::test]
async fn move_file_onto_non_existing_entry() {
    let (_base_dir, repo) = setup().await;

    repo.create_file("src.txt").await.unwrap();
    repo.move_entry("src.txt", "dst.txt").await.unwrap();

    assert_matches!(repo.open_file("src.txt").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_file("dst.txt").await, Ok(_));
}

#[tokio::test]
async fn move_file_onto_tombstone() {
    let (_base_dir, repo) = setup().await;

    repo.create_file("src.txt").await.unwrap();

    repo.create_file("dst.txt").await.unwrap();
    repo.remove_entry("dst.txt").await.unwrap();

    repo.move_entry("src.txt", "dst.txt").await.unwrap();

    assert_matches!(repo.open_file("src.txt").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_file("dst.txt").await, Ok(_));
}

#[tokio::test]
async fn move_file_onto_existing_file() {
    let (_base_dir, repo) = setup().await;

    let mut file = repo.create_file("src.txt").await.unwrap();
    file.write_all(b"src").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let mut file = repo.create_file("dst.txt").await.unwrap();
    file.write_all(b"dst").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    repo.move_entry("src.txt", "dst.txt").await.unwrap();

    assert_matches!(repo.open_file("src.txt").await, Err(Error::EntryNotFound));

    let mut file = repo.open_file("dst.txt").await.unwrap();
    assert_eq!(file.read_to_end().await.unwrap(), b"src");
}

#[tokio::test]
async fn move_file_onto_existing_directory() {
    let (_base_dir, repo) = setup().await;

    repo.create_file("src.txt").await.unwrap();
    repo.create_directory("dst").await.unwrap();

    assert_matches!(
        repo.move_entry("src.txt", "dst").await,
        Err(Error::EntryIsDirectory)
    )
}

#[tokio::test]
async fn move_directory_onto_non_existing_entry() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();
    repo.move_entry("src", "dst").await.unwrap();

    assert_matches!(repo.open_directory("src").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_directory("dst").await, Ok(_));
}

#[tokio::test]
async fn move_directory_onto_file_tombstone() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();
    repo.create_file("dst").await.unwrap();
    repo.remove_entry("dst").await.unwrap();

    repo.move_entry("src", "dst").await.unwrap();

    assert_matches!(repo.open_directory("src").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_directory("dst").await, Ok(_));
}

#[tokio::test]
async fn move_directory_onto_directory_tombstone() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();
    repo.create_directory("dst").await.unwrap();
    repo.remove_entry("dst").await.unwrap();

    repo.move_entry("src", "dst").await.unwrap();

    assert_matches!(repo.open_directory("src").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_directory("dst").await, Ok(_));
}

#[tokio::test]
async fn move_directory_onto_existing_empty_directory() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();
    repo.create_directory("dst").await.unwrap();

    repo.move_entry("src", "dst").await.unwrap();

    assert_matches!(repo.open_directory("src").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_directory("dst").await, Ok(_));
}

#[tokio::test]
async fn move_directory_onto_existing_non_empty_directory() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();

    repo.create_directory("dst").await.unwrap();
    repo.create_file("dst/file.txt").await.unwrap();

    assert_matches!(
        repo.move_entry("src", "dst").await,
        Err(Error::DirectoryNotEmpty)
    );
}

#[tokio::test]
async fn move_directory_onto_existing_file() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("src").await.unwrap();
    repo.create_file("dst").await.unwrap();

    assert_matches!(repo.move_entry("src", "dst").await, Err(Error::EntryIsFile));
}

#[tokio::test]
async fn move_file_into_non_existing_directory() {
    let (_base_dir, repo) = setup().await;

    repo.create_file("src.txt").await.unwrap();

    assert_matches!(
        repo.move_entry("src.txt", "missing/dst.txt").await,
        Err(Error::EntryNotFound)
    );
}

#[tokio::test]
async fn remove_open_file() {
    let (_base_dir, repo) = setup().await;

    let _file = repo.create_file("foo.txt").await.unwrap();

    repo.remove_entry("foo.txt").await.unwrap();
    assert_matches!(repo.open_file("foo.txt").await, Err(Error::EntryNotFound));
}

#[tokio::test]
async fn move_from_open_file() {
    let (_base_dir, repo) = setup().await;

    let _file = repo.create_file("src.txt").await.unwrap();

    repo.move_entry("src.txt", "dst.txt").await.unwrap();

    assert_matches!(repo.open_file("src.txt").await, Err(Error::EntryNotFound));
    assert_matches!(repo.open_file("dst.txt").await, Ok(_));
}

#[tokio::test]
async fn move_onto_open_file() {
    let (_base_dir, repo) = setup().await;

    let mut file = repo.create_file("src.txt").await.unwrap();
    file.write(b"src").await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let mut file = repo.create_file("dst.txt").await.unwrap();
    file.write(b"dst").await.unwrap();
    file.flush().await.unwrap();

    repo.move_entry("src.txt", "dst.txt").await.unwrap();

    assert_matches!(repo.open_file("src.txt").await, Err(Error::EntryNotFound));

    let mut file = repo.open_file("dst.txt").await.unwrap();
    assert_eq!(file.read_to_end().await.unwrap(), b"src");
}

// TODO: test reading / writing file that's been removed / moved from / moved onto

#[tokio::test]
async fn blind_access_non_empty_repo() {
    test_utils::init_log();

    let (_base_dir, pool) = db::create_temp().await.unwrap();
    let params = RepositoryParams::with_pool(pool);
    let local_secret = SetLocalSecret::random();

    // Create the repo and put a file in it.
    let repo = Repository::create(
        &params,
        Access::WriteLocked {
            local_read_secret: local_secret.clone(),
            local_write_secret: local_secret,
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    let mut file = repo.create_file("secret.txt").await.unwrap();
    file.write_all(b"redacted").await.unwrap();
    file.flush().await.unwrap();

    drop(file);
    drop(repo);

    // Reopen the repo first explicitly in blind mode and then using incorrect secret. The two ways
    // should be indistinguishable from each other.
    for (local_key, access_mode) in [
        (None, AccessMode::Blind),
        (Some(LocalSecret::random()), AccessMode::Write),
    ] {
        // Reopen the repo in blind mode.
        let repo = Repository::open(&params, local_key.clone(), access_mode)
            .await
            .unwrap_or_else(|_| {
                panic!(
                    "Repo should open in blind mode (local_key.is_some:{:?})",
                    local_key.is_some(),
                )
            });

        // Reading files is not allowed.
        assert_matches!(
            repo.open_file("secret.txt").await,
            Err(Error::PermissionDenied)
        );

        // Creating files is not allowed.
        assert_matches!(
            repo.create_file("hack.txt").await,
            Err(Error::PermissionDenied)
        );

        // Removing files is not allowed.
        assert_matches!(
            repo.remove_entry("secret.txt").await,
            Err(Error::PermissionDenied)
        );

        // Reading the root directory is not allowed either.
        assert_matches!(repo.open_directory("/").await, Err(Error::PermissionDenied));
    }
}

#[tokio::test]
async fn blind_access_empty_repo() {
    test_utils::init_log();

    let (_base_dir, pool) = db::create_temp().await.unwrap();
    let params = RepositoryParams::with_pool(pool);

    let local_secret = SetLocalSecret::random();

    // Create an empty repo.
    Repository::create(
        &params,
        Access::WriteLocked {
            local_read_secret: local_secret.clone(),
            local_write_secret: local_secret,
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    // Reopen the repo in blind mode.
    let repo = Repository::open(&params, Some(LocalSecret::random()), AccessMode::Blind)
        .await
        .unwrap();

    // Reading the root directory is not allowed.
    assert_matches!(repo.open_directory("/").await, Err(Error::PermissionDenied));
}

#[tokio::test]
async fn read_access_same_replica() {
    test_utils::init_log();

    let (_base_dir, pool) = db::create_temp().await.unwrap();
    let params = RepositoryParams::with_pool(pool);

    let repo = Repository::create(
        &params,
        Access::WriteUnlocked {
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    let mut file = repo.create_file("public.txt").await.unwrap();
    file.write_all(b"hello world").await.unwrap();
    file.flush().await.unwrap();

    drop(file);
    drop(repo);

    // Reopen the repo in read-only mode.
    let repo = Repository::open(&params, None, AccessMode::Read)
        .await
        .unwrap();

    // Reading files is allowed.
    let mut file = repo.open_file("public.txt").await.unwrap();

    let content = file.read_to_end().await.unwrap();
    assert_eq!(content, b"hello world");

    // Writing is not allowed.
    file.seek(SeekFrom::Start(0));
    // short writes that don't cross block boundaries don't trigger the permission check which is
    // why the following works...
    file.write_all(b"hello universe").await.unwrap();
    // ...but flushing the file is not allowed.
    assert_matches!(file.flush().await, Err(Error::PermissionDenied));

    drop(file);

    // Creating files is not allowed.
    assert_matches!(
        repo.create_file("hack.txt").await,
        Err(Error::PermissionDenied)
    );

    // Removing files is not allowed.
    assert_matches!(
        repo.remove_entry("public.txt").await,
        Err(Error::PermissionDenied)
    );
}

#[tokio::test]
async fn read_access_different_replica() {
    test_utils::init_log();

    let (_base_dir, pool) = db::create_temp().await.unwrap();

    let params_a = RepositoryParams::with_pool(pool.clone()).with_device_id(rand::random());
    let repo = Repository::create(
        &params_a,
        Access::WriteUnlocked {
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    let mut file = repo.create_file("public.txt").await.unwrap();
    file.write_all(b"hello world").await.unwrap();
    file.flush().await.unwrap();

    drop(file);
    drop(repo);

    let params_b = RepositoryParams::with_pool(pool).with_device_id(rand::random());
    let repo = Repository::open(&params_b, None, AccessMode::Read)
        .await
        .unwrap();

    let mut file = repo.open_file("public.txt").await.unwrap();
    let content = file.read_to_end().await.unwrap();
    assert_eq!(content, b"hello world");
}

#[tokio::test]
async fn truncate_forked_remote_file() {
    let (_base_dir, repo) = setup().await;

    let remote_id = PublicKey::random();
    tracing::info!(local_id = ?repo.local_branch().unwrap().id(), ?remote_id);

    create_remote_file(&repo, remote_id, "test.txt", b"foo").await;

    let local_branch = repo.local_branch().unwrap();
    let mut file = repo.open_file("test.txt").await.unwrap();
    file.fork(local_branch).await.unwrap();
    file.truncate(0).unwrap();
}

#[tokio::test]
async fn version_vector_create_file() {
    let (_base_dir, repo) = setup().await;
    let local_branch = repo.local_branch().unwrap();

    let root_vv_0 = local_branch.version_vector().await.unwrap();

    let mut file = repo.create_file("parent/test.txt").await.unwrap();

    let root_vv_1 = file
        .parent()
        .await
        .unwrap()
        .parent()
        .await
        .unwrap()
        .unwrap()
        .version_vector()
        .await
        .unwrap();
    let parent_vv_1 = file.parent().await.unwrap().version_vector().await.unwrap();
    let file_vv_1 = file.version_vector().await.unwrap();

    assert!(root_vv_1 > root_vv_0);

    file.write_all(b"blah").await.unwrap();
    file.flush().await.unwrap();

    let root_vv_2 = file
        .parent()
        .await
        .unwrap()
        .parent()
        .await
        .unwrap()
        .unwrap()
        .version_vector()
        .await
        .unwrap();
    let parent_vv_2 = file.parent().await.unwrap().version_vector().await.unwrap();
    let file_vv_2 = file.version_vector().await.unwrap();

    assert!(root_vv_2 > root_vv_1);
    assert!(parent_vv_2 > parent_vv_1);
    assert!(file_vv_2 > file_vv_1);
}

#[tokio::test]
async fn version_vector_deep_hierarchy() {
    let (_base_dir, repo) = setup().await;
    let local_branch = repo.local_branch().unwrap();
    let local_id = *local_branch.id();

    let depth = 10;
    let mut dirs = Vec::new();
    dirs.push(local_branch.open_or_create_root().await.unwrap());

    for i in 0..depth {
        let dir = dirs
            .last_mut()
            .unwrap()
            .create_directory(format!("dir-{i}"))
            .await
            .unwrap();
        dirs.push(dir);
    }

    // The first (root) directory gets version 1. Every next directory gets version of the root
    // directory + 1 but this also updates version vectors of all its ancestors, so in the end all
    // directories end up with the same version.
    for dir in dirs {
        assert_eq!(
            dir.version_vector().await.unwrap(),
            VersionVector::single(local_id, depth as u64 + 1)
        );
    }
}

#[tokio::test]
async fn version_vector_recreate_deleted_file() {
    let (_base_dir, repo) = setup().await;

    let local_id = *repo.local_branch().unwrap().id();

    let file = repo.create_file("test.txt").await.unwrap();
    drop(file);

    repo.remove_entry("test.txt").await.unwrap();

    // Removing the file makes its block unreachable. Wait for the worker to remove it, which
    // creates a new snapshot. Otherwise the number of snapshots before re-creating the file would
    // depend on whether the worker ran in the meantime.
    wait_for(&repo, async || repo.count_blocks().await.unwrap() <= 1).await;

    let file = repo.create_file("test.txt").await.unwrap();

    // 1 for the root directory, 1 for creating the file, 1 for removing the file, 1 for removing
    // its unreachable block and 1 for re-creating the file.
    assert_eq!(
        file.version_vector().await.unwrap(),
        VersionVector::single(local_id, 5)
    );
}

#[tokio::test]
async fn version_vector_fork() {
    use tokio::time;

    // TODO: this test would be more precise without merger. Consider converting it to a
    // joint_directory test.

    let (_base_dir, repo) = setup().await;

    let local_branch = repo.local_branch().unwrap();
    let remote_branch = repo
        .get_branch(PublicKey::random())
        .unwrap()
        .reopen(repo.secrets().keys().unwrap());

    tracing::info!(local_id = ?local_branch.id(), remote_id = ?remote_branch.id());

    time::timeout(Duration::from_secs(5), async move {
        let mut remote_root = remote_branch.open_or_create_root().await.unwrap();
        let mut remote_parent = remote_root.create_directory("parent".into()).await.unwrap();
        let mut file = create_file_in_directory(&mut remote_parent, "foo.txt", &[]).await;

        remote_parent.refresh().await.unwrap();
        let remote_parent_vv = remote_parent.version_vector().await.unwrap();
        let remote_file_vv = file.version_vector().await.unwrap();

        tracing::info!("step 1");
        file.fork(local_branch.clone()).await.unwrap();
        tracing::info!("step 2");

        let local_file_vv_0 = file.version_vector().await.unwrap();
        assert_eq!(local_file_vv_0, remote_file_vv);

        let local_parent_vv_0 = local_branch
            .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
            .await
            .unwrap()
            .lookup("parent")
            .unwrap()
            .version_vector()
            .clone();

        assert!(local_parent_vv_0 <= remote_parent_vv);

        drop(file);

        // modify the file and fork again
        let mut file = remote_parent
            .lookup("foo.txt")
            .unwrap()
            .file()
            .unwrap()
            .open()
            .await
            .unwrap();
        file.write_all(b"hello").await.unwrap();
        file.flush().await.unwrap();

        remote_parent.refresh().await.unwrap();
        let remote_parent_vv = remote_parent.version_vector().await.unwrap();
        let remote_file_vv = file.version_vector().await.unwrap();

        file.fork(local_branch.clone()).await.unwrap();

        let local_file_vv_1 = file.version_vector().await.unwrap();
        assert_eq!(local_file_vv_1, remote_file_vv);
        assert!(local_file_vv_1 > local_file_vv_0);

        let local_parent_vv_1 = local_branch
            .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
            .await
            .unwrap()
            .lookup("parent")
            .unwrap()
            .version_vector()
            .clone();

        assert!(local_parent_vv_1 <= remote_parent_vv);
        assert!(local_parent_vv_1 >= local_parent_vv_0);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn version_vector_empty_directory() {
    let (_base_dir, repo) = setup().await;

    let local_branch = repo.local_branch().unwrap();
    let local_id = *local_branch.id();

    let dir = repo.create_directory("stuff").await.unwrap();

    // 1 for the root directory and 1 for the directory itself.
    assert_eq!(
        dir.version_vector().await.unwrap(),
        VersionVector::single(local_id, 2)
    );
}

#[tokio::test]
async fn version_vector_moved_non_empty_directory() {
    let (_base_dir, repo) = setup().await;

    repo.create_directory("foo").await.unwrap();
    repo.create_file("foo/stuff.txt").await.unwrap();

    let vv_0 = repo
        .local_branch()
        .unwrap()
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap()
        .lookup("foo")
        .unwrap()
        .version_vector()
        .clone();

    repo.move_entry("foo", "bar").await.unwrap();

    let vv_1 = repo
        .local_branch()
        .unwrap()
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap()
        .lookup("bar")
        .unwrap()
        .version_vector()
        .clone();

    assert!(vv_1 > vv_0);
}

#[tokio::test]
async fn version_vector_file_moved_over_tombstone() {
    let (_base_dir, repo) = setup().await;

    let mut file = repo.create_file("old.txt").await.unwrap();
    file.write_all(b"a").await.unwrap();
    file.flush().await.unwrap();

    let vv_0 = file.version_vector().await.unwrap();

    drop(file);
    repo.remove_entry("old.txt").await.unwrap();

    let vv_1 = repo
        .local_branch()
        .unwrap()
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap()
        .lookup("old.txt")
        .unwrap()
        .version_vector()
        .clone();
    assert!(vv_1 > vv_0);

    repo.create_file("new.txt").await.unwrap();
    repo.move_entry("new.txt", "old.txt").await.unwrap();

    let vv_2 = repo
        .local_branch()
        .unwrap()
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap()
        .lookup("old.txt")
        .unwrap()
        .version_vector()
        .clone();

    assert!(vv_2 > vv_1);
}

#[tokio::test]
async fn file_conflict_modify_local() {
    let (_base_dir, repo) = setup().await;

    let local_branch = repo.local_branch().unwrap();
    let local_id = *local_branch.id();

    let remote_id = PublicKey::random();
    let remote_branch = repo
        .get_branch(remote_id)
        .unwrap()
        .reopen(repo.secrets().keys().unwrap());

    // Create two concurrent versions of the same file.
    let local_file = create_file_in_branch(&local_branch, "test.txt", b"local v1").await;
    let local_vv_0 = local_file.version_vector().await.unwrap();
    drop(local_file);

    let remote_file = create_file_in_branch(&remote_branch, "test.txt", b"remote v1").await;
    let remote_vv_0 = remote_file.version_vector().await.unwrap();
    drop(remote_file);

    // Modify the local version.
    let mut local_file = repo.open_file_version("test.txt", &local_id).await.unwrap();
    local_file.write_all(b"local v2").await.unwrap();
    local_file.flush().await.unwrap();
    drop(local_file);

    let mut local_file = repo.open_file_version("test.txt", &local_id).await.unwrap();
    assert_eq!(local_file.read_to_end().await.unwrap(), b"local v2");
    assert!(local_file.version_vector().await.unwrap() > local_vv_0);

    let mut remote_file = repo
        .open_file_version("test.txt", &remote_id)
        .await
        .unwrap();
    assert_eq!(remote_file.read_to_end().await.unwrap(), b"remote v1");
    assert_eq!(remote_file.version_vector().await.unwrap(), remote_vv_0);
}

#[tokio::test]
async fn file_conflict_attempt_to_fork_and_modify_remote() {
    let (_base_dir, repo) = setup().await;

    let local_branch = repo.local_branch().unwrap();

    let remote_id = PublicKey::random();
    let remote_branch = repo
        .get_branch(remote_id)
        .unwrap()
        .reopen(repo.secrets().keys().unwrap());

    // Create two concurrent versions of the same file.
    create_file_in_branch(&local_branch, "test.txt", b"local v1").await;
    create_file_in_branch(&remote_branch, "test.txt", b"remote v1").await;

    // Attempt to fork the remote version (fork is required to modify it)
    let mut remote_file = repo
        .open_file_version("test.txt", &remote_id)
        .await
        .unwrap();
    assert_matches!(
        remote_file.fork(local_branch).await,
        Err(Error::EntryExists)
    );
}

#[tokio::test]
async fn size() {
    let (_base_dir, repo) = setup().await;
    assert_eq!(repo.size().await.unwrap().to_bytes(), 0);

    let mut file = repo.create_file("test.txt").await.unwrap();

    // 2 blocks: 1 for the file and 1 for the root dir
    assert_eq!(
        repo.size().await.unwrap().to_bytes(),
        2 * (BLOCK_SIZE + BlockId::SIZE + BLOCK_NONCE_SIZE) as u64
    );

    // 1 block size + 1 byte == 2 blocks
    let content = random_bytes(BLOCK_SIZE - blob::HEADER_SIZE + 1);
    file.write_all(&content).await.unwrap();
    file.flush().await.unwrap();

    // 3 blocks: 2 for the file and 1 for the root dir
    assert_eq!(
        repo.size().await.unwrap().to_bytes(),
        3 * (BLOCK_SIZE + BlockId::SIZE + BLOCK_NONCE_SIZE) as u64
    );
}

#[tokio::test]
async fn access_mode() {
    let secret1 = SetLocalSecret::random();
    let secret2 = SetLocalSecret::random();

    // TODO: given the large number of cases, consider converting this to a proptest.

    #[rustfmt::skip]
    let cases = [
        (

            // read access
            AccessChange::Enable(None),
            // write access
            AccessChange::Enable(None),
            // test steps
            vec![
                // params to `set_access_mode`                    expected mode
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Read),
                (AccessMode::Write, None,                         AccessMode::Write),
            ],
        ),
        (
            AccessChange::Enable(None),
            AccessChange::Enable(Some(secret1.clone())),
            vec![
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Blind, Some(secret1.clone().into()), AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Read),
                (AccessMode::Read,  Some(secret1.clone().into()), AccessMode::Read),
                (AccessMode::Write, None,                         AccessMode::Read),
                (AccessMode::Write, Some(secret1.clone().into()), AccessMode::Write),
            ],
        ),
        (
            AccessChange::Enable(Some(secret1.clone())),
            AccessChange::Enable(Some(secret1.clone())),
            vec![
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Blind, Some(secret1.clone().into()), AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Blind),
                (AccessMode::Write, None,                         AccessMode::Blind),
                (AccessMode::Read,  Some(secret1.clone().into()), AccessMode::Read),
                (AccessMode::Write, Some(secret1.clone().into()), AccessMode::Write),
            ],
        ),
        (
            AccessChange::Enable(Some(secret1.clone())),
            AccessChange::Enable(Some(secret2.clone())),
            vec![
                (AccessMode::Blind, None, AccessMode::Blind),
                (AccessMode::Blind, Some(secret1.clone().into()), AccessMode::Blind),
                (AccessMode::Blind, Some(secret2.clone().into()), AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Blind),
                (AccessMode::Write, None,                         AccessMode::Blind),
                (AccessMode::Read,  Some(secret1.clone().into()), AccessMode::Read),
                (AccessMode::Write, Some(secret2.clone().into()), AccessMode::Write),
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Read,  Some(secret2.clone().into()), AccessMode::Read),
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Write, Some(secret1.clone().into()), AccessMode::Read),
            ],
        ),
        (
            AccessChange::Enable(None),
            AccessChange::Disable,
            vec![
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Read),
                (AccessMode::Write, None,                         AccessMode::Read),
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Write, None,                         AccessMode::Read),
            ],
        ),
        (
            AccessChange::Disable,
            AccessChange::Disable,
            vec![
                (AccessMode::Blind, None,                         AccessMode::Blind),
                (AccessMode::Read,  None,                         AccessMode::Blind),
                (AccessMode::Write, None,                         AccessMode::Blind),
            ],
        ),
    ];

    // TODO: test also wrong local secret
    // TODO: test "nonsensical" cases, e.g., enabling write mode but disabling read mode, etc...

    for (read, write, steps) in cases {
        let (_base_dir, repo) = setup().await;

        let span = tracing::info_span!("set_access", ?read, ?write);

        async move {
            repo.set_access(Some(read), Some(write)).await.unwrap();

            for (set_mode, set_secret, expected_mode) in steps {
                tracing::info!(?set_mode, ?set_secret, ?expected_mode);

                repo.set_access_mode(set_mode, set_secret).await.unwrap();
                assert_eq!(repo.access_mode(), expected_mode);
            }
        }
        .instrument(span)
        .await;
    }
}

#[tokio::test]
async fn set_access_mode_is_idempotent() {
    test_utils::init_log();

    let base_dir = TempDir::new().unwrap();
    let params = RepositoryParams::new(base_dir.path().join("repo.db"));
    let local_secret = SetLocalSecret::random();

    let repo = Repository::create(
        &params,
        Access::WriteLocked {
            local_read_secret: local_secret.clone(),
            local_write_secret: local_secret.clone(),
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    repo.close().await.unwrap();

    let repo = Repository::open(&params, None, AccessMode::Blind)
        .await
        .unwrap();

    repo.set_access_mode(AccessMode::Write, Some(local_secret.into()))
        .await
        .unwrap();
    let writer_id_0 = *repo.local_branch().unwrap().id();

    repo.set_access_mode(AccessMode::Write, None).await.unwrap();
    let writer_id_1 = *repo.local_branch().unwrap().id();

    assert_eq!(writer_id_0, writer_id_1);
}

// FIXME: This sometimes fails because of a bug in sqlx: https://github.com/launchbadge/sqlx/issues/3217
#[ignore]
#[tokio::test]
async fn aux_db_files_are_deleted_on_close() {
    test_utils::init_log();

    let (temp_dir, repo) = setup().await;
    repo.close().await.unwrap();

    let entries: Vec<_> = ReadDirStream::new(fs::read_dir(temp_dir.path()).await.unwrap())
        .map_ok(|entry| entry.path())
        .try_collect()
        .await
        .unwrap();
    assert_eq!(entries, [temp_dir.path().join(DEFAULT_REPO_NAME)]);
}

#[tokio::test]
async fn export() {
    let (base_dir, src_repo) = setup().await;

    // Create some content
    let src_content = random_bytes(1024);

    let mut file = src_repo.create_file("test.dat").await.unwrap();
    file.write_all(&src_content).await.unwrap();
    file.flush().await.unwrap();
    drop(file);

    let dst_path = base_dir.path().join("export.db");
    src_repo.export(&dst_path).await.unwrap();

    // Verify the export has no aux files
    let mut read_dir = fs::read_dir(base_dir.path()).await.unwrap();
    let mut entries = Vec::new();

    while let Some(path) = read_dir.next_entry().await.unwrap().map(|e| e.path()) {
        if path.starts_with(&dst_path) {
            entries.push(path);
        }
    }

    assert_eq!(entries, slice::from_ref(&dst_path));

    // Open the exported repo
    let dst_repo = Repository::open(&RepositoryParams::new(dst_path), None, AccessMode::Write)
        .await
        .unwrap();

    // Verify the repo is read-only with no password
    assert_eq!(dst_repo.access_mode(), AccessMode::Read);

    // Verify we can read the content
    let mut file = dst_repo.open_file("test.dat").await.unwrap();
    let dst_content = file.read_to_end().await.unwrap();
    assert_eq!(dst_content, src_content);

    // Verify we can lock the repo and then unlock it without password
    dst_repo
        .set_access_mode(AccessMode::Blind, None)
        .await
        .unwrap();
    dst_repo
        .set_access_mode(AccessMode::Read, None)
        .await
        .unwrap();
    assert_eq!(dst_repo.access_mode(), AccessMode::Read);
}

#[tokio::test]
async fn repository_size_decreases_after_delete() {
    let (_base_dir, repo_path) = {
        let (base_dir, repo) = setup().await;
        let repo_path = base_dir.path().join(DEFAULT_REPO_NAME);
        repo.close().await.unwrap();
        (base_dir, repo_path)
    };
    let file_size: u64 = 1024 * 1024;

    let repo_size_initial = fs::metadata(&repo_path).await.unwrap().len();
    tracing::info!(?repo_size_initial);

    {
        let repo = Repository::open(&RepositoryParams::new(&repo_path), None, AccessMode::Write)
            .await
            .unwrap();
        let mut file = repo.create_file("data").await.unwrap();
        write_random_data(&mut file, file_size as usize).await;
        file.flush().await.unwrap();
        repo.close().await.unwrap();
    }

    ensure_aux_db_files_are_deleted(&repo_path).await;

    let repo_size_after_create = fs::metadata(&repo_path).await.unwrap().len();
    tracing::info!(?repo_size_after_create);
    assert!(
        repo_size_after_create >= repo_size_initial + file_size,
        "actual size: {}, expected min size: {}",
        repo_size_after_create,
        repo_size_initial + file_size
    );

    {
        let repo = Repository::open(&RepositoryParams::new(&repo_path), None, AccessMode::Write)
            .await
            .unwrap();
        repo.remove_entry("data").await.unwrap();

        wait_for(&repo, async || repo.count_blocks().await.unwrap() <= 1).await;

        repo.close().await.unwrap();
    }

    ensure_aux_db_files_are_deleted(&repo_path).await;

    let repo_size_after_delete = fs::metadata(&repo_path).await.unwrap().len();
    tracing::info!(?repo_size_after_delete);
    assert!(
        repo_size_after_delete <= repo_size_after_create - file_size,
        "actual size: {}, expected max size: {}",
        repo_size_after_delete,
        repo_size_after_create - file_size
    );
}

const DEFAULT_REPO_NAME: &str = "repo.db";

async fn setup() -> (TempDir, Repository) {
    test_utils::init_log();

    let base_dir = TempDir::new().unwrap();
    let repo = Repository::create(
        &RepositoryParams::new(base_dir.path().join(DEFAULT_REPO_NAME)),
        Access::WriteUnlocked {
            secrets: WriteSecrets::random(),
        },
    )
    .await
    .unwrap();

    (base_dir, repo)
}

async fn read_file(repo: &Repository, path: impl AsRef<Utf8Path>) -> Vec<u8> {
    let mut file = repo.open_file(path).await.unwrap();
    file.read_to_end().await.unwrap()
}

#[instrument(skip(repo, content), fields(content.len = content.len()))]
async fn create_remote_file(
    repo: &Repository,
    remote_id: PublicKey,
    name: &str,
    content: &[u8],
) -> File {
    let remote_branch = repo
        .get_branch(remote_id)
        .unwrap()
        .reopen(repo.secrets().keys().unwrap());

    create_file_in_branch(&remote_branch, name, content).await
}

async fn create_file_in_branch(branch: &Branch, name: &str, content: &[u8]) -> File {
    let mut root = branch.open_or_create_root().await.unwrap();
    create_file_in_directory(&mut root, name, content).await
}

async fn create_file_in_directory(dir: &mut Directory, name: &str, content: &[u8]) -> File {
    let mut file = dir.create_file(name.into()).await.unwrap();
    file.write_all(content).await.unwrap();
    file.flush().await.unwrap();
    file
}

fn random_bytes(size: usize) -> Vec<u8> {
    let mut buffer = vec![0; size];
    rand::rng().fill(&mut buffer[..]);
    buffer
}

async fn write_random_data(file: &mut File, size: usize) {
    let mut buffer = [0u8; 4 * 1024];
    let mut remaining = size;
    let mut rng = rand::rng();

    while remaining > 0 {
        let chunk_size = buffer.len().min(remaining);
        rng.fill(&mut buffer[..chunk_size]);
        file.write_all(&buffer).await.unwrap();
        remaining -= chunk_size;
    }
}

async fn wait_for_notification(rx: &mut Receiver<Event>) {
    match timeout(Duration::from_secs(5), rx.recv()).await {
        Ok(Ok(_)) => (),
        Ok(Err(RecvError::Lagged(_))) => (),
        Ok(Err(RecvError::Closed)) => {
            panic!("notification channel unexpectedly closed")
        }
        Err(_) => panic!("timeout waiting for notification"),
    }
}

async fn wait_for<F, Fut>(repo: &Repository, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut rx = repo.subscribe();

    time::timeout(Duration::from_secs(10), async {
        loop {
            if f().await {
                break;
            }

            wait_for_notification(&mut rx).await
        }
    })
    .await
    .expect("timeout waiting for condition")
}

// HACK: Due to a [bug in sqlx][1], the db aux files are not always deleted after a repository is
// closed. As a workaround, this function reopens and closes the repository until the aux files are
// gone.
//
// [1]: https://github.com/launchbadge/sqlx/issues/3217
async fn ensure_aux_db_files_are_deleted(repo_path: &Path) {
    let expected_files = [repo_path.to_owned()];

    loop {
        if ReadDirStream::new(fs::read_dir(repo_path.parent().unwrap()).await.unwrap())
            .map_ok(|entry| entry.path())
            .try_collect::<Vec<_>>()
            .await
            .unwrap()
            == expected_files
        {
            break;
        }

        Repository::open(&RepositoryParams::new(repo_path), None, AccessMode::Blind)
            .await
            .unwrap()
            .close()
            .await
            .unwrap();
    }
}
