use super::*;
use crate::{
    access_control::WriteSecrets,
    branch::{Branch, BranchShared},
    crypto::{Hash, sign::PublicKey},
    db,
    directory::{DirectoryFallback, DirectoryLocking},
    event::EventSender,
    protocol::RootNodeFilter,
    store::Store,
    test_utils,
    version_vector::VersionVector,
};
use assert_matches::assert_matches;
use camino::Utf8PathBuf;
use futures_util::future;
use rand::{SeedableRng, rngs::StdRng};
use tempfile::TempDir;

#[tokio::test]
async fn no_conflict() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();
    create_file(&mut root0, "file0.txt", &[]).await;

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    create_file(&mut root1, "file1.txt", &[]).await;

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1]);
    let entries: Vec<_> = root.entries().collect();

    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name(), "file0.txt");
    assert_eq!(entries[0].entry_type(), EntryType::File);
    assert_eq!(entries[1].name(), "file1.txt");
    assert_eq!(entries[1].entry_type(), EntryType::File);

    for (index, entry) in entries.iter().enumerate() {
        let name = format!("file{index}.txt");

        let lookup: Vec<_> = root.lookup(&name).collect();
        assert_eq!(lookup.len(), 1);
        assert_eq!(lookup[0].name(), entry.name());

        let lookup_unique = root.lookup_unique(&name).unwrap();
        assert_eq!(lookup_unique.name(), entry.name());
    }
}

#[tokio::test]
async fn conflict_independent_files() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();
    create_file(&mut root0, "file.txt", &[]).await;

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    create_file(&mut root1, "file.txt", &[]).await;

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1]);

    let entries: Vec<_> = root.entries().collect();
    assert_eq!(entries.len(), 2);

    let file0 = entries
        .iter()
        .find(|file| file.first_branch().id() == branch0.id())
        .unwrap();

    let unique_name = conflict::create_unique_name("file.txt", branch0.id());

    assert_eq!(file0.name(), "file.txt");
    assert_eq!(&file0.unique_name(), &unique_name);

    let file_ref = root.lookup_unique(&unique_name).unwrap().file().unwrap();
    assert_eq!(file_ref.name(), file0.name());
    assert_eq!(file_ref.branch().id(), branch0.id());

    let file1 = entries
        .iter()
        .find(|file| file.first_branch().id() == branch1.id())
        .unwrap();

    let unique_name = conflict::create_unique_name("file.txt", branch1.id());

    assert_eq!(file1.name(), "file.txt");
    assert_eq!(&file1.unique_name(), &unique_name);

    let file_ref = root.lookup_unique(&unique_name).unwrap().file().unwrap();
    assert_eq!(file_ref.name(), file1.name());
    assert_eq!(file_ref.branch().id(), branch1.id());

    let entries: Vec<_> = root.lookup("file.txt").collect();
    assert_eq!(entries.len(), 2);
    assert!(
        entries
            .iter()
            .any(|entry| entry.first_branch().id() == branch0.id()),
    );
    assert!(
        entries
            .iter()
            .any(|entry| entry.first_branch().id() == branch1.id())
    );

    assert_matches!(root.lookup_unique("file.txt"), Err(Error::AmbiguousEntry));

    assert_unique_and_ordered(2, root.entries());
}

#[tokio::test]
async fn conflict_forked_files() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();
    create_file(&mut root0, "file.txt", b"one").await;

    // Fork the file into branch 1 and then modify it.
    let mut file1 = open_file(&root0, "file.txt").await;

    file1.fork(branch1.clone()).await.unwrap();
    file1.write_all(b"two").await.unwrap();
    file1.flush().await.unwrap();
    drop(file1);

    // Modify the file by branch 0 as well, to create concurrent versions
    let mut file0 = open_file(&root0, "file.txt").await;
    file0.write_all(b"three").await.unwrap();
    file0.flush().await.unwrap();

    // Refresh branch 0's root to reflect the changes
    root0.refresh().await.unwrap();

    // Open branch 1's root dir which should have been created in the process.
    let root1 = branch1
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap();

    let root = JointDirectory::new(Some(branch1.clone()), [root0, root1]);

    let entries: Vec<_> = root.entries().collect();
    assert_eq!(entries.len(), 2);

    for branch in [&branch0, &branch1] {
        let file = entries
            .iter()
            .find(|entry| entry.first_branch().id() == branch.id())
            .unwrap();
        assert_eq!(file.name(), "file.txt");
        assert_eq!(
            &file.unique_name(),
            &conflict::create_unique_name("file.txt", branch.id())
        );
    }

    assert_unique_and_ordered(2, root.entries());
}

#[tokio::test]
async fn conflict_directories() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();
    root0.create_directory("dir".to_owned()).await.unwrap();

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    root1.create_directory("dir".to_owned()).await.unwrap();

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1]);

    let directories: Vec<_> = root
        .entries()
        .map(|entry| entry.directory().unwrap())
        .collect();
    assert_eq!(directories.len(), 1);
    assert_eq!(directories[0].name(), "dir");
    assert_eq!(directories[0].unique_name(), "dir");
}

#[tokio::test]
async fn conflict_file_and_single_version_directory() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();

    create_file(&mut root0, "config", &[]).await;

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    root1.create_directory("config".to_owned()).await.unwrap();

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1]);

    let entries: Vec<_> = root.entries().collect();
    assert_eq!(entries.len(), 2);

    let file_entry = entries
        .iter()
        .find(|entry| matches!(entry, JointEntryRef::File(_)))
        .unwrap();

    assert_eq!(file_entry.name(), "config");
    assert_eq!(
        &file_entry.unique_name(),
        &conflict::create_unique_name("config", branch0.id())
    );

    let dir_entry = entries
        .iter()
        .find(|entry| matches!(entry, JointEntryRef::Directory(_)))
        .unwrap();

    assert_eq!(dir_entry.name(), "config");
    assert_eq!(
        &dir_entry.unique_name(),
        &conflict::create_unique_name("config", branch1.id())
    );

    let entries = root.lookup("config");
    assert_eq!(entries.count(), 2);

    assert_matches!(root.lookup_unique("config"), Err(Error::AmbiguousEntry));

    let name = conflict::create_unique_name("config", branch0.id());
    let entry = root.lookup_unique(&name).unwrap();
    assert_eq!(entry.entry_type(), EntryType::File);
    assert_eq!(entry.file().unwrap().branch().id(), branch0.id());

    let name = conflict::create_unique_name("config", branch1.id());
    let entry = root.lookup_unique(&name).unwrap();
    assert_eq!(entry.entry_type(), EntryType::Directory);
}

#[tokio::test]
async fn conflict_file_and_multi_version_directory() {
    let (_base_dir, mut branches): (_, [_; 3]) = setup().await;

    // Sort the branches by their ids because directory disambiguator is the lexicographically
    // first branch id.
    branches.sort_by(|lhs, rhs| lhs.id().cmp(rhs.id()));
    let [branch0, branch1, branch2] = branches;

    let mut root0 = branch0.open_or_create_root().await.unwrap();
    create_file(&mut root0, "config", &[]).await;

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    root1.create_directory("config".to_owned()).await.unwrap();

    let mut root2 = branch2.open_or_create_root().await.unwrap();
    root2.create_directory("config".to_owned()).await.unwrap();

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1, root2]);

    let entries: Vec<_> = root.entries().collect();
    assert_eq!(entries.len(), 2);

    let file_entry = entries
        .iter()
        .find(|entry| matches!(entry, JointEntryRef::File(_)))
        .unwrap();

    assert_eq!(
        &file_entry.unique_name(),
        &conflict::create_unique_name("config", branch0.id())
    );

    let dir_entry = entries
        .iter()
        .find(|entry| matches!(entry, JointEntryRef::Directory(_)))
        .unwrap();

    assert_eq!(
        &dir_entry.unique_name(),
        &conflict::create_unique_name("config", branch1.id())
    );
}

#[tokio::test]
async fn conflict_identical_versions() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    // Create a file by one branch.
    let mut root0 = branch0.open_or_create_root().await.unwrap();
    create_file(&mut root0, "file.txt", b"one").await;

    // Fork it into the other branch, creating an identical version of it.
    let mut file1 = open_file(&root0, "file.txt").await;
    file1.fork(branch1.clone()).await.unwrap();

    let root1 = branch1
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap();

    // Create joint directory using branch 1 as the local branch.
    let root = JointDirectory::new(Some(branch1.clone()), [root0, root1]);

    // The file appears among the entries only once...
    assert_eq!(root.entries().count(), 1);

    // ...and it is the local version.
    let file = root
        .entries()
        .next()
        .unwrap()
        .file()
        .unwrap()
        .open()
        .await
        .unwrap();
    assert_eq!(file.branch().id(), branch1.id());
    drop(file);

    // The file can also be retrieved using `lookup`...
    let mut versions = root.lookup("file.txt");
    assert!(versions.next().is_some());
    assert!(versions.next().is_none());

    // ...and `lookup_version` using the author branch:
    root.lookup_version("file.txt", branch0.id()).unwrap();
}

// TODO: test conflict_forked_directories
// TODO: test conflict_multiple_files_and_directories
// TODO: test conflict_file_with_name_containing_branch_prefix

#[tokio::test]
async fn cd_into_concurrent_directory() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut root0 = branch0.open_or_create_root().await.unwrap();

    let mut dir0 = root0.create_directory("pics".to_owned()).await.unwrap();
    create_file(&mut dir0, "dog.jpg", &[]).await;

    let mut root1 = branch1.open_or_create_root().await.unwrap();
    let mut dir1 = root1.create_directory("pics".to_owned()).await.unwrap();
    create_file(&mut dir1, "cat.jpg", &[]).await;

    let root = JointDirectory::new(Some(branch0.clone()), [root0, root1]);
    let dir = root.cd("pics").await.unwrap();

    let entries: Vec<_> = dir.entries().collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name(), "cat.jpg");
    assert_eq!(entries[1].name(), "dog.jpg");
}

#[tokio::test]
async fn merge_locally_non_existing_file() {
    // 0 - local, 1 - remote
    let (_base_dir, [branch0, branch1]) = setup().await;

    let content = b"cat";

    // Create local root dir
    let mut local_root = branch0.open_or_create_root().await.unwrap();

    // Create remote root dir
    let mut remote_root = branch1.open_or_create_root().await.unwrap();

    // Create a file in the remote root
    create_file(&mut remote_root, "cat.jpg", content).await;

    // Construct a joint directory over both root dirs and merge it.
    JointDirectory::new(
        Some(branch0.clone()),
        [local_root.clone(), remote_root.clone()],
    )
    .merge()
    .await
    .unwrap();

    local_root.refresh().await.unwrap();

    // Verify the file now exists in the local branch.
    let local_content = open_file(&local_root, "cat.jpg")
        .await
        .read_to_end()
        .await
        .unwrap();
    assert_eq!(local_content, content);

    // Local branch is up to date
    assert!(
        local_root.version_vector().await.unwrap() >= remote_root.version_vector().await.unwrap()
    );
}

#[tokio::test]
async fn merge_locally_older_file() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let content_v0 = b"version 0";
    let content_v1 = b"version 1";

    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut remote_root = branch1.open_or_create_root().await.unwrap();

    // Create a file in the remote root
    create_file(&mut remote_root, "cat.jpg", content_v0).await;

    remote_root.refresh().await.unwrap();

    // Merge to transfer the file to the local branch
    JointDirectory::new(
        Some(branch0.clone()),
        [local_root.clone(), remote_root.clone()],
    )
    .merge()
    .await
    .unwrap();

    // Modify the file by the remote branch
    update_file(&remote_root, "cat.jpg", content_v1, &branch1).await;

    local_root.refresh().await.unwrap();
    remote_root.refresh().await.unwrap();

    JointDirectory::new(
        Some(branch0.clone()),
        [local_root.clone(), remote_root.clone()],
    )
    .merge()
    .await
    .unwrap();

    local_root.refresh().await.unwrap();

    let local_content = open_file(&local_root, "cat.jpg")
        .await
        .read_to_end()
        .await
        .unwrap();
    assert_eq!(local_content, content_v1);

    // Local branch is up to date
    let local_vv = local_root.version_vector().await.unwrap();
    let remote_vv = remote_root.version_vector().await.unwrap();

    assert!(local_vv >= remote_vv, "{local_vv:?} >= {remote_vv:?}");
}

#[tokio::test]
async fn merge_locally_newer_file() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let content_v0 = b"version 0";
    let content_v1 = b"version 1";

    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut remote_root = branch1.open_or_create_root().await.unwrap();

    create_file(&mut remote_root, "cat.jpg", content_v0).await;

    JointDirectory::new(
        Some(branch0.clone()),
        [local_root.clone(), remote_root.clone()],
    )
    .merge()
    .await
    .unwrap();

    // Modify the file by the local branch
    local_root.refresh().await.unwrap();
    update_file(&local_root, "cat.jpg", content_v1, &branch0).await;

    JointDirectory::new(Some(branch0.clone()), [local_root.clone(), remote_root])
        .merge()
        .await
        .unwrap();

    let local_content = local_root
        .lookup("cat.jpg")
        .unwrap()
        .file()
        .unwrap()
        .open()
        .await
        .unwrap()
        .read_to_end()
        .await
        .unwrap();
    assert_eq!(local_content, content_v1);
}

// https://github.com/equalitie/ouisync/issues/118
//
// The directory content is a snapshot taken when the directory is opened, but its version vector
// is loaded fresh from the db during the merge. If the remote branch changes between those two
// points, the merge must not mark the local branch as happening-after the remote one, otherwise
// the remote changes would be lost (the remote branch would get pruned).
//
// Ignored because it currently fails. Remove the `#[ignore]` once the issue is fixed.
#[ignore = "https://github.com/equalitie/ouisync/issues/118"]
#[tokio::test]
async fn merge_with_remote_updated_after_directory_loaded() {
    let (_base_dir, [local_branch, remote_branch]) = setup().await;

    let content_v0 = b"version 0";
    let content_local = b"local version";
    let content_remote = b"remote version";

    // Remote creates the file, local merges it and then modifies it so the local version of the
    // file happens-after the remote one.
    let mut remote_root = remote_branch.open_or_create_root().await.unwrap();
    create_file(&mut remote_root, "cat.jpg", content_v0).await;

    merge(&[&local_branch, &remote_branch]).await.unwrap();

    let local_root = local_branch.open_or_create_root().await.unwrap();
    update_file(&local_root, "cat.jpg", content_local, &local_branch).await;

    // Load both versions of the directory for merging.
    let local_root = local_branch.open_or_create_root().await.unwrap();
    let remote_root = remote_branch.open_or_create_root().await.unwrap();
    let mut joint = JointDirectory::new(Some(local_branch.clone()), [local_root, remote_root]);

    // Meanwhile, the remote branch modifies the file (simulates a new remote snapshot being
    // completed). The two file versions are now concurrent.
    let remote_root = remote_branch.open_or_create_root().await.unwrap();
    update_file(&remote_root, "cat.jpg", content_remote, &remote_branch).await;

    // Merge using the now outdated directory snapshots.
    joint.merge().await.unwrap();

    // The remote changes are not in the local branch so the local branch must not happen-after the
    // remote one.
    let local_root = local_branch.open_or_create_root().await.unwrap();
    let remote_root = remote_branch.open_or_create_root().await.unwrap();

    let local_vv = local_root.version_vector().await.unwrap();
    let remote_vv = remote_root.version_vector().await.unwrap();

    let local_content = open_file(&local_root, "cat.jpg")
        .await
        .read_to_end()
        .await
        .unwrap();

    #[allow(clippy::neg_cmp_op_on_partial_ord)]
    let remote_changes_kept = !(local_vv >= remote_vv) || local_content == content_remote;

    assert!(
        remote_changes_kept,
        "remote changes lost: local branch {local_vv:?} happens-after remote branch {remote_vv:?} \
         but local file content is {:?}",
        String::from_utf8_lossy(&local_content),
    );

    // A subsequent merge with fresh snapshots must surface the conflict.
    assert_matches!(
        merge(&[&local_branch, &remote_branch]).await,
        Ok(MergeStatus::Conflict)
    );
}

mod attempt_to_merge_concurrent_file {
    use super::*;

    #[tokio::test]
    async fn in_root() {
        test_utils::init_log();

        let (_base_dir, [local_branch, remote_branch]) = setup().await;
        case(local_branch, remote_branch, "/").await;
    }

    #[tokio::test]
    async fn in_subdirectory() {
        test_utils::init_log();

        let (_base_dir, [local_branch, remote_branch]) = setup().await;
        case(local_branch, remote_branch, "dir").await;
    }

    async fn case(local_branch: Branch, remote_branch: Branch, dir_path: &str) {
        let mut remote_dir = remote_branch
            .ensure_directory_exists(dir_path.into())
            .await
            .unwrap();
        create_file(&mut remote_dir, "cat.jpg", b"v0").await;

        merge(&[&local_branch, &remote_branch])
            .instrument(tracing::info_span!("merge 1"))
            .await
            .unwrap();

        let mut local_dir = local_branch
            .ensure_directory_exists(dir_path.into())
            .await
            .unwrap();

        remote_dir.refresh().await.unwrap();

        // Modify the file by both branches concurrently
        update_file(&local_dir, "cat.jpg", b"v1", &local_branch).await;
        update_file(&remote_dir, "cat.jpg", b"v2", &remote_branch).await;

        local_dir.refresh().await.unwrap();
        remote_dir.refresh().await.unwrap();

        assert_matches!(
            merge(&[&local_branch, &remote_branch])
                .instrument(tracing::info_span!("merge 2"))
                .await,
            Ok(MergeStatus::Conflict)
        );

        local_dir.refresh().await.unwrap();

        // The local version is unchanged
        let content = open_file(&local_dir, "cat.jpg")
            .await
            .read_to_end()
            .await
            .unwrap();
        assert_eq!(content, b"v1");

        // The branches are still concurrent
        let local_vv = local_branch.version_vector().await.unwrap();
        let remote_vv = remote_branch.version_vector().await.unwrap();
        assert_eq!(local_vv.partial_cmp(&remote_vv), None);
    }
}

mod merge_is_commutative {
    use super::*;
    use crate::test_utils;

    macro_rules! case {
        ($(#[$attr:meta])? $name:ident, $content_a:expr, $content_b:expr $(,)?) => {
            $(#[$attr])?
            #[tokio::test]
            async fn $name() {
                let (d0, d1) = run($content_a, $content_b).await;
                assert_eq!(d0, d1);
            }
        };
    }

    async fn run(content_a: &[&str], content_b: &[&str]) -> (Dump, Dump) {
        test_utils::init_log();

        let (_base_dir, [a, b]) = setup().await;

        async {
            generate(&a, content_a).await.unwrap();
            generate(&b, content_b).await.unwrap();
        }
        .instrument(tracing::info_span!("arrange"))
        .await;

        // Run the test on staging branches (cloned from the original branches and wiped out before
        // each sub-case) to prevent the sub-cases from affecting each other.
        let staging_id_a = PublicKey::random();
        let staging_id_b = PublicKey::random();

        // Sub-case 0: merge(a, b)
        let d0 = async {
            let staging_a = a.clone_into(staging_id_a).await.unwrap();
            let staging_b = b.clone_into(staging_id_b).await.unwrap();

            merge(&[&staging_b, &staging_a]).await.unwrap();

            dump_branch(&staging_b).await.unwrap()
        }
        .instrument(tracing::info_span!("act: (a, b)"))
        .await;

        // Sub-case 1: merge(b, a)
        let d1 = async {
            remove_branches(a.store(), &[staging_id_a, staging_id_b])
                .await
                .unwrap();

            let staging_a = a.clone_into(staging_id_a).await.unwrap();
            let staging_b = b.clone_into(staging_id_b).await.unwrap();

            merge(&[&staging_a, &staging_b]).await.unwrap();

            dump_branch(&staging_a).await.unwrap()
        }
        .instrument(tracing::info_span!("act: (b, a)"))
        .await;

        (d0, d1)
    }

    case!(empty_and_empty, &[], &[]);
    case!(file_and_empty, &["file.txt"], &[]);
    case!(file_a_and_file_b, &["file-a.txt"], &["file-b.txt"]);
    case!(dir_and_empty, &["dir"], &[]);
    case!(dir_and_dir, &["dir"], &["dir"]);
    case!(dir_a_and_dir_b, &["dir-a"], &["dir-b"]);
    case!(dir_and_file, &["dir"], &["file.txt"]);
    case!(dir_with_file_and_empty, &["dir/file.txt"], &[]);
    case!(dir_with_file_and_file, &["dir/file-a.txt"], &["file-b.txt"]);
    case!(
        dir_with_subdir_and_dir_with_subdir,
        &["dir/subdir"],
        &["dir/subdir"]
    );
}

mod merge_is_associative {
    use super::*;

    macro_rules! case {
        ($(#[$attr:meta])? $name:ident, $content_a:expr, $content_b:expr, $content_c:expr $(,)?) => {
            $(#[$attr])?
            #[tokio::test]
            async fn $name() {
                let (vv0, vv1) = run($content_a, $content_b, $content_c).await;
                assert_eq!(vv0, vv1);
            }
        };
    }

    async fn run(content_a: &[&str], content_b: &[&str], content_c: &[&str]) -> (Dump, Dump) {
        test_utils::init_log();

        let (_base_dir, [a, b, c]) = setup().await;

        async {
            generate(&a, content_a).await.unwrap();
            generate(&b, content_b).await.unwrap();
            generate(&c, content_c).await.unwrap();
        }
        .instrument(tracing::info_span!("arrange"))
        .await;

        // Run the test on staging branches (cloned from the original branches and wiped out before
        // each sub-case) to prevent the sub-cases from affecting each other.
        let staging_id_a = PublicKey::random();
        let staging_id_b = PublicKey::random();
        let staging_id_c = PublicKey::random();

        // Sub-case 0: merge(merge(a, b), c)
        let d0 = async {
            let staging_a = a.clone_into(staging_id_a).await.unwrap();
            let staging_b = b.clone_into(staging_id_b).await.unwrap();
            let staging_c = c.clone_into(staging_id_c).await.unwrap();

            merge(&[&staging_b, &staging_a]).await.unwrap();
            merge(&[&staging_c, &staging_b]).await.unwrap();

            dump_branch(&staging_a).await.unwrap()
        }
        .instrument(tracing::info_span!("act: ((a, b), c)"))
        .await;

        // Sub-case 1: merge(a, merge(b, c))
        let d1 = async {
            remove_branches(a.store(), &[staging_id_a, staging_id_b, staging_id_c])
                .await
                .unwrap();

            let staging_a = a.clone_into(staging_id_a).await.unwrap();
            let staging_b = b.clone_into(staging_id_b).await.unwrap();
            let staging_c = c.clone_into(staging_id_c).await.unwrap();

            merge(&[&staging_c, &staging_b]).await.unwrap();
            merge(&[&staging_c, &staging_a]).await.unwrap();

            dump_branch(&staging_a).await.unwrap()
        }
        .instrument(tracing::info_span!("act: (a, (b, c))"))
        .await;

        (d0, d1)
    }

    case!(empty_and_empty_and_empty, &[], &[], &[]);
    case!(file_and_empty_and_empty, &["file.txt"], &[], &[]);
    case!(empty_and_file_and_empty, &[], &["file.txt"], &[]);
    case!(empty_and_empty_and_file, &[], &[], &["file.txt"]);
    case!(
        file_a_and_file_b_and_empty,
        &["file-a.txt"],
        &["file-b.txt"],
        &[],
    );
    case!(
        file_a_and_empty_and_file_c,
        &["file-a.txt"],
        &[],
        &["file-c.txt"],
    );
    case!(
        empty_and_file_b_and_file_c,
        &[],
        &["file-b.txt"],
        &["file-c.txt"],
    );
    case!(
        file_a_and_file_b_and_file_c,
        &["file-a.txt"],
        &["file-b.txt"],
        &["file-c.txt"],
    );

    // TODO: more cases
}

mod merge_is_idempotent {
    use super::*;

    macro_rules! case {
        ($name:ident, $content_a:expr, $content_b:expr) => {
            #[tokio::test]
            async fn $name() {
                let (d0, d1) = run($content_a, $content_b).await;
                assert_eq!(d0, d1);
            }
        };
    }

    async fn run(content_a: &[&str], content_b: &[&str]) -> (Dump, Dump) {
        let (_base_dir, [branch_a, branch_b]) = setup().await;

        generate(&branch_a, content_a).await.unwrap();
        generate(&branch_b, content_b).await.unwrap();

        merge(&[&branch_a, &branch_b]).await.unwrap();
        let d0 = dump_branch(&branch_a).await.unwrap();

        merge(&[&branch_a, &branch_b]).await.unwrap();
        let d1 = dump_branch(&branch_a).await.unwrap();

        (d0, d1)
    }

    case!(empty_and_empty, &[], &[]);
    case!(file_and_empty, &["file.txt"], &[]);
    case!(empty_and_file, &[], &["file.txt"]);
    case!(file_a_and_file_b, &["file-a.txt"], &["file-b.txt"]);
    case!(dir_and_empty, &["dir"], &[]);
    case!(empty_and_dir, &[], &["dir"]);
    case!(dir_and_dir, &["dir"], &["dir"]);
    case!(dir_a_and_dir_b, &["dir-a"], &["dir-b"]);
    case!(dir_and_file, &["dir"], &["file.txt"]);
    case!(file_and_dir, &["file.txt"], &["dir"]);
    case!(dir_with_file_and_empty, &["dir/file.txt"], &[]);
    case!(empty_and_dir_with_file, &[], &["dir/file.txt"]);
    case!(dir_with_file_and_file, &["dir/file-a.txt"], &["file-b.txt"]);
    case!(file_and_dir_with_file, &["file-a.txt"], &["dir/file-b.txt"]);
}

#[tokio::test]
async fn merge_create_file_roundtrip() {
    let (_base_dir, [branch_l, branch_r]) = setup().await;

    let root_l = branch_l.open_or_create_root().await.unwrap();
    let mut root_r = branch_r.open_or_create_root().await.unwrap();

    // remote: create the file
    create_file(&mut root_r, "cat.jpg", b"v0").await;

    let vv_l_0 = branch_l.version_vector().await.unwrap();
    let vv_r_0 = branch_r.version_vector().await.unwrap();

    // local: merge from remote
    JointDirectory::new(Some(branch_l.clone()), [root_l.clone(), root_r.clone()])
        .merge()
        .await
        .unwrap();

    let vv_l_1 = branch_l.version_vector().await.unwrap();
    assert!(vv_l_1 > vv_l_0);
    assert!(vv_l_1 > vv_r_0);

    // remote: merge from local
    JointDirectory::new(Some(branch_r.clone()), [root_l.clone(), root_r.clone()])
        .merge()
        .await
        .unwrap();

    let vv_r_1 = branch_r.version_vector().await.unwrap();
    assert_eq!(vv_l_1, vv_r_1);

    // local: merge from remote - this has no effect
    JointDirectory::new(Some(branch_l.clone()), [root_l.clone(), root_r.clone()])
        .merge()
        .await
        .unwrap();

    let vv_l_2 = branch_l.version_vector().await.unwrap();
    assert_eq!(vv_l_2, vv_l_1);

    // remote: merge from local - this has no effect either
    JointDirectory::new(Some(branch_r.clone()), [root_l, root_r])
        .merge()
        .await
        .unwrap();

    let vv_r_2 = branch_r.version_vector().await.unwrap();
    assert_eq!(vv_r_2, vv_r_1);
}

#[tokio::test]
async fn merge_create_and_remove_file() {
    let (_base_dir, [branch_l, branch_r]) = setup().await;

    tracing::info!(local = ?branch_l.id(), remote = ?branch_r.id());

    let mut root_l = branch_l.open_or_create_root().await.unwrap();
    let mut root_r = branch_r.open_or_create_root().await.unwrap();

    // local: create the file
    create_file(&mut root_l, "monkey.jpg", b"v0").await;

    root_l.refresh().await.unwrap();

    // remote: merge from local
    JointDirectory::new(Some(branch_r.clone()), [root_l.clone(), root_r.clone()])
        .merge()
        .instrument(tracing::info_span!("merge local -> remote"))
        .await
        .unwrap();

    root_r.refresh().await.unwrap();

    // remote: remove the file
    let file_vv = root_r
        .lookup("monkey.jpg")
        .unwrap()
        .version_vector()
        .clone();
    root_r
        .remove_entry("monkey.jpg", branch_r.id(), &file_vv)
        .instrument(tracing::info_span!("remove"))
        .await
        .unwrap();

    // local: merge from remote
    JointDirectory::new(Some(branch_l.clone()), [root_l.clone(), root_r.clone()])
        .merge()
        .instrument(tracing::info_span!("merge remote -> local"))
        .await
        .unwrap();

    let vv_l = branch_l.version_vector().await.unwrap();
    let vv_r = branch_r.version_vector().await.unwrap();

    assert_eq!(vv_l, vv_r);
}

#[tokio::test]
async fn merge_remote_only() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut remote_root = branch1.open_or_create_root().await.unwrap();
    create_file(&mut remote_root, "cat.jpg", b"v0").await;

    // When passing only the remote dir to the joint directory the merge still works.
    JointDirectory::new(Some(branch0.clone()), [remote_root])
        .merge()
        .await
        .unwrap();

    let local_root = branch0
        .open_root(DirectoryLocking::Enabled, DirectoryFallback::Disabled)
        .await
        .unwrap();
    local_root.lookup("cat.jpg").unwrap();
}

#[tokio::test]
async fn merge_sequential_modifications() {
    let (_base_dir, [branch0, branch1]) = setup_with_rng(StdRng::seed_from_u64(0)).await;

    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut remote_root = branch1.open_or_create_root().await.unwrap();

    // Create a file by local, then modify it by remote, then read it back by local verifying
    // the modification by remote got through.

    create_file(&mut local_root, "dog.jpg", b"v0").await;
    local_root.refresh().await.unwrap();

    let vv0 = read_version_vector(&local_root, "dog.jpg").await;

    JointDirectory::new(
        Some(branch1.clone()),
        [remote_root.clone(), local_root.clone()],
    )
    .merge()
    .await
    .unwrap();

    remote_root.refresh().await.unwrap();

    let vv1 = read_version_vector(&remote_root, "dog.jpg").await;
    assert_eq!(vv1, vv0);

    update_file(&remote_root, "dog.jpg", b"v1", &branch1).await;
    remote_root.refresh().await.unwrap();

    let vv2 = read_version_vector(&remote_root, "dog.jpg").await;
    assert!(vv2 > vv1);

    JointDirectory::new(Some(branch0.clone()), [local_root.clone(), remote_root])
        .merge()
        .await
        .unwrap();

    local_root.refresh().await.unwrap();

    let entry = local_root.lookup("dog.jpg").unwrap().file().unwrap();
    assert_eq!(entry.version_vector(), &vv2);

    let content = entry.open().await.unwrap().read_to_end().await.unwrap();
    assert_eq!(content, b"v1");
}

#[tokio::test]
async fn merge_concurrent_directories() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut local_dir = local_root.create_directory("dir".into()).await.unwrap();
    create_file(&mut local_dir, "dog.jpg", &[]).await;

    local_dir.refresh().await.unwrap();
    let local_dir_vv = local_dir.version_vector().await.unwrap();

    let mut remote_root = branch1.open_or_create_root().await.unwrap();
    let mut remote_dir = remote_root.create_directory("dir".into()).await.unwrap();
    create_file(&mut remote_dir, "cat.jpg", &[]).await;

    remote_dir.refresh().await.unwrap();
    let remote_dir_vv = remote_dir.version_vector().await.unwrap();

    JointDirectory::new(Some(branch0.clone()), [local_root.clone(), remote_root])
        .merge()
        .await
        .unwrap();

    local_root.refresh().await.unwrap();

    assert_eq!(local_root.entries().count(), 1);

    let entry = local_root.entries().next().unwrap();
    assert_eq!(entry.name(), "dir");
    assert_matches!(entry, EntryRef::Directory(_));

    // version vectors are merged
    assert_eq!(entry.version_vector(), &local_dir_vv.merged(&remote_dir_vv));

    let dir = open_directory(&local_root, "dir").await;
    assert_eq!(dir.entries().count(), 2);

    dir.lookup("dog.jpg").unwrap().file().unwrap();
    dir.lookup("cat.jpg").unwrap().file().unwrap();
}

#[tokio::test]
async fn merge_file_and_tombstone() {
    // Create two branches.
    let (_base_dir, [branch_l, branch_r]) = setup().await;

    // Create a file in the local one.
    let mut root_l = branch_l.open_or_create_root().await.unwrap();
    let mut file = create_file(&mut root_l, "dog.jpg", &[]).await;
    let file_vv = file.version_vector().await.unwrap();

    // Fork the file into the remote branch.
    let mut root_r = branch_r.open_or_create_root().await.unwrap();
    file.fork(branch_r.clone()).await.unwrap();
    drop(file);

    // Remove the file in the remote branch.
    root_r
        .remove_entry("dog.jpg", branch_r.id(), &file_vv)
        .await
        .unwrap();

    // Merge should remove the file from the local branch.
    JointDirectory::new(Some(branch_l.clone()), [root_l.clone(), root_r])
        .merge()
        .await
        .unwrap();

    root_l.refresh().await.unwrap();

    assert_eq!(root_l.entries().count(), 1);

    let entry = root_l.entries().next().unwrap();

    assert_eq!(entry.name(), "dog.jpg");
    assert!(entry.is_tombstone());
}

#[tokio::test]
async fn merge_moved_file() {
    // Create two branches.
    let (_base_dir, [branch0, branch1]) = setup().await;

    let dir_name = "b";
    let file_name = "a";
    let file_content = b"content of the file";

    // Create a file in the local one.
    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut file = create_file(&mut local_root, file_name, file_content).await;

    // Fork the file into the remote branch
    let mut remote_root = branch1.open_or_create_root().await.unwrap();
    file.fork(branch1.clone()).await.unwrap();

    // Drop the file otherwise moving it would be blocked (https://github.com/equalitie/ouisync/issues/58)
    drop(file);

    remote_root.refresh().await.unwrap();

    // Create a new directory in the remote branch
    let mut dir = remote_root
        .create_directory(dir_name.to_owned())
        .await
        .unwrap();

    // Move the file into the new directory
    remote_root
        .move_entry(file_name, &mut dir, file_name)
        .await
        .unwrap();

    // Merge back into the local branch
    JointDirectory::new(Some(branch0.clone()), [local_root.clone(), remote_root])
        .merge()
        .await
        .unwrap();

    local_root.refresh().await.unwrap();

    // The file is moved from it's original location to the new directory
    assert_matches!(local_root.lookup(file_name), Ok(EntryRef::Tombstone(_)));

    let dir = open_directory(&local_root, dir_name).await;
    let mut file = dir
        .lookup(file_name)
        .unwrap()
        .file()
        .unwrap()
        .open()
        .await
        .unwrap();

    assert_eq!(file.read_to_end().await.unwrap(), file_content);
}

mod merge_concurrent_file_and_directory {
    use super::*;

    #[tokio::test]
    async fn local_file_remote_directory() {
        case(Case::LocalFileRemoteDirectory).await
    }

    #[tokio::test]
    async fn local_directory_remote_file() {
        case(Case::LocalDirectoryRemoteFile).await
    }

    enum Case {
        LocalFileRemoteDirectory,
        LocalDirectoryRemoteFile,
    }

    async fn case(case: Case) {
        test_utils::init_log();

        let (_base_dir, [branch_a, branch_b]) = setup().await;

        let mut root_a = branch_a.open_or_create_root().await.unwrap();
        create_file(&mut root_a, "config", b"...").await;

        let mut root_b = branch_b.open_or_create_root().await.unwrap();
        root_b.create_directory("config".to_owned()).await.unwrap();

        let (branch_l, branch_r) = match case {
            Case::LocalFileRemoteDirectory => (branch_a, branch_b),
            Case::LocalDirectoryRemoteFile => (branch_b, branch_a),
        };

        let status = merge(&[&branch_l, &branch_r]).await.unwrap();
        assert_matches!(status, MergeStatus::Conflict);

        root_a.refresh().await.unwrap();
        root_b.refresh().await.unwrap();

        assert!(root_a.lookup("config").unwrap().is_file());
        assert!(root_b.lookup("config").unwrap().is_directory());
    }
}

#[tokio::test]
async fn merge_file_over_outdated_directory() {
    let (_base_dir, [branch_a, branch_b]) = setup().await;

    // A: create the directory
    let mut root_a = branch_a.open_or_create_root().await.unwrap();
    root_a.create_directory("config".to_string()).await.unwrap();

    // B: merge with A
    merge(&[&branch_b, &branch_a]).await.unwrap();

    // B: delete the directory and replace it with a file
    let mut root_b = branch_b.open_or_create_root().await.unwrap();
    let vv = root_b.lookup("config").unwrap().version_vector().clone();
    root_b
        .remove_entry("config", branch_b.id(), &vv)
        .await
        .unwrap();
    root_b.create_file("config".to_string()).await.unwrap();

    // A: merge with B
    let status = merge(&[&branch_a, &branch_b]).await.unwrap();
    assert_matches!(status, MergeStatus::Completed);

    root_a.refresh().await.unwrap();
    assert!(root_a.lookup("config").unwrap().is_file());
}

#[tokio::test]
async fn merge_directory_over_outdated_file() {
    test_utils::init_log();

    let (_base_dir, [branch_a, branch_b]) = setup().await;

    // A: create the file
    let mut root_a = branch_a.open_or_create_root().await.unwrap();
    root_a.create_file("config".to_string()).await.unwrap();

    // B: merge with A
    merge(&[&branch_b, &branch_a]).await.unwrap();

    // B: delete the file and replace it with a directory
    let mut root_b = branch_b.open_or_create_root().await.unwrap();
    let vv = root_b.lookup("config").unwrap().version_vector().clone();
    root_b
        .remove_entry("config", branch_b.id(), &vv)
        .await
        .unwrap();
    root_b.create_directory("config".to_string()).await.unwrap();

    // A: merge with B
    let status = merge(&[&branch_a, &branch_b]).await.unwrap();
    assert_matches!(status, MergeStatus::Completed);

    root_a.refresh().await.unwrap();
    assert!(root_a.lookup("config").unwrap().is_directory());
}

// When merging concurrent file/directory and tombstone (that is, one branch updated the
// file/directory and the other deleted it concurrently), the file/directory always wins.
mod merge_concurrent_update_and_delete {
    use super::*;

    enum LocalAction {
        Update,
        Delete,
    }

    #[tokio::test]
    #[instrument]
    async fn local_file_remote_tombstone() {
        case(EntryType::File, LocalAction::Update).await
    }

    #[tokio::test]
    #[instrument]
    async fn local_tombstone_remote_file() {
        case(EntryType::File, LocalAction::Delete).await
    }

    #[tokio::test]
    #[instrument]
    async fn local_directory_remote_tombstone() {
        case(EntryType::Directory, LocalAction::Update).await
    }

    #[tokio::test]
    #[instrument]
    async fn local_tombstone_remote_directory() {
        case(EntryType::Directory, LocalAction::Delete).await
    }

    async fn case(content: EntryType, local: LocalAction) {
        test_utils::init_log();

        let (_base_dir, [branch_a, branch_b]) = setup().await;

        // A: create file/directory
        let mut root_a = branch_a.open_or_create_root().await.unwrap();
        match content {
            EntryType::File => {
                create_file(&mut root_a, "entry", b"a v1").await;
            }
            EntryType::Directory => {
                root_a.create_directory("entry".to_owned()).await.unwrap();
            }
        }

        // B: merge with A
        merge(&[&branch_b, &branch_a])
            .instrument(tracing::info_span!("merge 1"))
            .await
            .unwrap();

        // B: delete the file/directory
        let mut root_b = branch_b.open_or_create_root().await.unwrap();
        let entry_vv = root_b.lookup("entry").unwrap().version_vector().clone();
        root_b
            .remove_entry("entry", branch_b.id(), &entry_vv)
            .await
            .unwrap();

        // A: update the file/directory concurrently
        match content {
            EntryType::File => {
                update_file(&root_a, "entry", b"a v2", &branch_a).await;
            }
            EntryType::Directory => {
                open_directory(&root_a, "entry")
                    .await
                    .create_file("file".to_owned())
                    .await
                    .unwrap();
            }
        }

        let (branch_l, branch_r) = match local {
            LocalAction::Update => (branch_a, branch_b),
            LocalAction::Delete => (branch_b, branch_a),
        };

        let mut root_l = branch_l.open_or_create_root().await.unwrap();
        let entry_vv_l_before = root_l.lookup("entry").unwrap().version_vector().clone();

        let root_r = branch_r.open_or_create_root().await.unwrap();
        let entry_vv_r_before = root_r.lookup("entry").unwrap().version_vector().clone();

        // local: merge with remote - no conflict
        let status = merge(&[&branch_l, &branch_r])
            .instrument(tracing::info_span!("merge 2"))
            .await
            .unwrap();
        assert_matches!(status, MergeStatus::Completed);

        // local: the file/directory exists
        root_l.refresh().await.unwrap();
        let entry = root_l.lookup("entry").unwrap();
        match content {
            EntryType::File => assert_matches!(entry, EntryRef::File(_)),
            EntryType::Directory => assert_matches!(entry, EntryRef::Directory(_)),
        }

        // local: the file/directory is happens-after both the local and remote pre-merge entry
        let entry_vv_l_after = entry.version_vector();
        assert_eq!(
            entry_vv_l_after.partial_cmp(&entry_vv_l_before),
            Some(Ordering::Greater)
        );
        assert_eq!(
            entry_vv_l_after.partial_cmp(&entry_vv_r_before),
            Some(Ordering::Greater)
        );
    }
}

// TODO: merge directory with missing blocks

// Moving an entry created by another writer must not change the version of that writer in the
// root version vector (a local operation must change only the version of the local writer).
#[tokio::test]
async fn move_entry_created_by_other_writer() {
    let (_base_dir, [branch_a, branch_b]) = setup().await;

    // A creates a file
    let mut root_a = branch_a.open_or_create_root().await.unwrap();
    drop(create_file(&mut root_a, "src", b"content").await);

    // B merges it
    merge(&[&branch_b, &branch_a]).await.unwrap();

    let vv_a = branch_a.version_vector().await.unwrap();
    let vv_b_before = branch_b.version_vector().await.unwrap();
    assert_eq!(vv_b_before.get(branch_a.id()), vv_a.get(branch_a.id()));

    // B moves (renames) it
    let mut root_b = branch_b.open_or_create_root().await.unwrap();
    let mut dst_dir = root_b.clone();
    root_b.move_entry("src", &mut dst_dir, "dst").await.unwrap();

    let vv_b_after = branch_b.version_vector().await.unwrap();

    assert_eq!(
        vv_b_after.get(branch_a.id()),
        vv_b_before.get(branch_a.id()),
        "B's version vector before move: {vv_b_before:?}, after: {vv_b_after:?}"
    );
}

#[tokio::test]
async fn remove_non_empty_subdirectory() {
    let (_base_dir, [branch0, branch1]) = setup().await;

    let mut local_root = branch0.open_or_create_root().await.unwrap();
    let mut local_dir = local_root.create_directory("dir0".into()).await.unwrap();
    create_file(&mut local_dir, "foo.txt", &[]).await;
    drop(local_dir);

    local_root.create_directory("dir1".into()).await.unwrap();

    let mut remote_root = branch1.open_or_create_root().await.unwrap();
    let mut remote_dir = remote_root.create_directory("dir0".into()).await.unwrap();
    create_file(&mut remote_dir, "bar.txt", &[]).await;
    drop(remote_dir);

    remote_root.create_directory("dir2".into()).await.unwrap();

    let mut root = JointDirectory::new(Some(branch0.clone()), [local_root.clone(), remote_root]);

    root.remove_entry_recursively("dir0").await.unwrap();

    assert_matches!(root.lookup("dir0").next(), None);
    assert!(root.lookup("dir1").next().is_some());
    assert!(root.lookup("dir2").next().is_some());

    local_root.refresh().await.unwrap();
    assert_matches!(local_root.lookup("dir0"), Ok(EntryRef::Tombstone(_)));
    assert_matches!(local_root.lookup("dir1"), Ok(EntryRef::Directory(_)));
}

// Removing a remote entry before the merge must not prevent the other entries from being merged
// later.
#[tokio::test]
async fn remove_remote_entry_then_merge() {
    let (_base_dir, [local, remote]) = setup().await;

    let mut remote_root = remote.open_or_create_root().await.unwrap();
    create_file(&mut remote_root, "a.txt", b"a").await;
    create_file(&mut remote_root, "b.txt", b"b").await;
    remote_root.refresh().await.unwrap();

    let local_root = local.open_or_create_root().await.unwrap();
    JointDirectory::new(Some(local.clone()), [local_root, remote_root])
        .remove_entry("b.txt")
        .await
        .unwrap();

    assert_matches!(merge(&[&local, &remote]).await, Ok(MergeStatus::Completed));

    let local_root = local.open_or_create_root().await.unwrap();
    assert_matches!(local_root.lookup("a.txt"), Ok(EntryRef::File(_)));
    assert_matches!(local_root.lookup("b.txt"), Ok(EntryRef::Tombstone(_)));
}

// Renaming a directory in one branch while concurrently modifying it in another branch must keep
// both the renamed directory and the concurrently modified original one, each with its own content.
//
// FIXME: currently broken because moving an entry keeps its blob id, so the renamed directory
// and the concurrently modified original end up sharing the same blob after the merge.
#[ignore]
#[tokio::test]
async fn merge_renamed_directory_concurrent_with_update() {
    let (_base_dir, [local, remote]) = setup().await;

    let mut remote_root = remote.open_or_create_root().await.unwrap();
    let mut remote_dir = remote_root.create_directory("d".into()).await.unwrap();
    create_file(&mut remote_dir, "f1.txt", b"one").await;
    merge(&[&local, &remote]).await.unwrap();

    // Remote renames "d" to "a"
    remote_root.refresh().await.unwrap();
    let mut remote_root_dst = remote_root.clone();
    remote_root
        .move_entry("d", &mut remote_root_dst, "a")
        .await
        .unwrap();

    // Local concurrently creates a file in "d"
    let local_root = local.open_or_create_root().await.unwrap();
    let mut local_dir = open_directory(&local_root, "d").await;
    create_file(&mut local_dir, "f2.txt", b"two").await;

    assert_matches!(merge(&[&local, &remote]).await, Ok(MergeStatus::Completed));

    let local_root = local.open_or_create_root().await.unwrap();

    let dir_a = open_directory(&local_root, "a").await;
    assert_eq!(entry_names(&dir_a), ["f1.txt"]);

    let dir_d = open_directory(&local_root, "d").await;
    assert_eq!(entry_names(&dir_d), ["f1.txt", "f2.txt"]);
}

// Renaming a file in one branch while concurrently modifying it in another branch must keep both
// the renamed file and the concurrently modified original one, each with its own content.
//
// FIXME: currently broken because moving an entry keeps its blob id, so the renamed file
// and the concurrently modified original end up sharing the same blob after the merge.
#[ignore]
#[tokio::test]
async fn merge_renamed_file_concurrent_with_update() {
    let (_base_dir, [local, remote]) = setup().await;

    let mut remote_root = remote.open_or_create_root().await.unwrap();
    drop(create_file(&mut remote_root, "f.txt", b"one").await);
    merge(&[&local, &remote]).await.unwrap();

    // Remote renames "f.txt" to "a.txt"
    remote_root.refresh().await.unwrap();
    let mut remote_root_dst = remote_root.clone();
    remote_root
        .move_entry("f.txt", &mut remote_root_dst, "a.txt")
        .await
        .unwrap();

    // Local concurrently modifies "f.txt"
    let local_root = local.open_or_create_root().await.unwrap();
    drop(update_file(&local_root, "f.txt", b"two", &local).await);

    assert_matches!(merge(&[&local, &remote]).await, Ok(MergeStatus::Completed));

    let local_root = local.open_or_create_root().await.unwrap();

    assert_eq!(
        open_file(&local_root, "a.txt")
            .await
            .read_to_end()
            .await
            .unwrap(),
        b"one"
    );
    assert_eq!(
        open_file(&local_root, "f.txt")
            .await
            .read_to_end()
            .await
            .unwrap(),
        b"two"
    );
}

async fn setup<const N: usize>() -> (TempDir, [Branch; N]) {
    setup_with_rng::<N>(rand::make_rng()).await
}

// Useful for debugging non-deterministic failures.
async fn setup_with_rng<const N: usize>(mut rng: StdRng) -> (TempDir, [Branch; N]) {
    let (base_dir, pool) = db::create_temp().await.unwrap();
    let store = Store::new(pool);
    let event_tx = EventSender::new(1);
    let secrets = WriteSecrets::generate(&mut rng);
    let shared = BranchShared::new();

    let branches = [(); N].map(|_| {
        let id = PublicKey::generate(&mut rng);
        Branch::new(
            id,
            store.clone(),
            secrets.clone().into(),
            shared.clone(),
            event_tx.clone(),
        )
    });

    (base_dir, branches)
}

fn assert_unique_and_ordered<'a, I>(count: usize, mut entries: I)
where
    I: Iterator<Item = JointEntryRef<'a>>,
{
    let prev = entries.next();

    if prev.is_none() {
        assert!(count == 0);
        return;
    }

    let mut prev = prev.unwrap();
    let mut prev_i = 1;

    for entry in entries {
        assert!(prev.unique_name() < entry.unique_name());
        prev_i += 1;
        prev = entry;
    }

    assert_eq!(prev_i, count);
}

#[instrument(skip_all, fields(name = name, content.len = content.len()))]
async fn create_file(parent: &mut Directory, name: &str, content: &[u8]) -> File {
    let mut file = parent.create_file(name.to_owned()).await.unwrap();

    if !content.is_empty() {
        file.write_all(content).await.unwrap();
        file.flush().await.unwrap();
    }

    file
}

#[instrument(
    skip_all,
    fields(name = name, content.len = content.len(), local_branch.id = ?local_branch.id())
)]
async fn update_file(
    parent: &Directory,
    name: &str,
    content: &[u8],
    local_branch: &Branch,
) -> File {
    let mut file = open_file(parent, name).await;

    file.fork(local_branch.clone()).await.unwrap();

    file.truncate(0).unwrap();
    file.write_all(content).await.unwrap();
    file.flush().await.unwrap();

    file
}

async fn open_file(parent: &Directory, name: &str) -> File {
    parent
        .lookup(name)
        .unwrap()
        .file()
        .unwrap()
        .open()
        .await
        .unwrap()
}

async fn open_directory(parent: &Directory, name: &str) -> Directory {
    parent
        .lookup(name)
        .unwrap()
        .directory()
        .unwrap()
        .open(DirectoryFallback::Disabled)
        .await
        .unwrap()
}

fn entry_names(dir: &Directory) -> Vec<&str> {
    dir.entries()
        .filter(|entry| !matches!(entry, EntryRef::Tombstone(_)))
        .map(|entry| entry.name())
        .collect()
}

async fn read_version_vector(parent: &Directory, name: &str) -> VersionVector {
    parent
        .lookup(name)
        .unwrap()
        .file()
        .unwrap()
        .version_vector()
        .clone()
}

/// Generate content in the branch. `content` is a list of paths of entries to generate. If a path
/// has extension, a file at the path is generated (including all its ancestors). Otherwise a
/// directory is generated.
async fn generate(branch: &Branch, content: &[&str]) -> Result<()> {
    for path in content {
        let path = Utf8Path::new(path);

        if path.extension().is_some() {
            branch.ensure_file_exists(path).await?;
        } else {
            branch.ensure_directory_exists(path).await?;
        }
    }

    Ok(())
}

/// Merge all branches into the first one.
async fn merge(branches: &[&Branch]) -> Result<MergeStatus> {
    let roots = future::try_join_all(branches.iter().map(|branch| branch.open_or_create_root()))
        .await
        .unwrap();

    let (status, _) = JointDirectory::new(Some(branches[0].clone()), roots)
        .merge()
        .await?;

    Ok(status)
}

async fn remove_branches(store: &Store, ids: &[PublicKey]) -> Result<()> {
    let mut tx = store.begin_write().await?;

    for id in ids {
        match tx
            .load_latest_approved_root_node_unpinned(id, RootNodeFilter::Any)
            .await
        {
            Ok(node) => tx.remove_branch(&node).await?,
            Err(store::Error::BranchNotFound) => (),
            Err(error) => return Err(error.into()),
        }
    }

    tx.commit().await?;

    Ok(())
}

#[derive(Eq, PartialEq, Debug)]
struct Dump {
    hash: Hash,
    entries: Vec<(Utf8PathBuf, VersionVector)>,
}

async fn dump_branch(branch: &Branch) -> Result<Dump> {
    let root = branch.open_or_create_root().await?;
    let path = Utf8Path::new("/");

    let mut entries = vec![(path.to_owned(), branch.version_vector().await?)];

    dump_directory_into(&root, path, &mut entries).await?;

    let hash = branch.proof().await?.hash;

    Ok(Dump { hash, entries })
}

#[async_recursion]
async fn dump_directory_into(
    dir: &Directory,
    path: &Utf8Path,
    out: &mut Vec<(Utf8PathBuf, VersionVector)>,
) -> Result<()> {
    for entry in dir.entries() {
        let path = path.join(entry.name());
        out.push((path.clone(), entry.version_vector().clone()));

        if let Ok(entry) = entry.directory() {
            let dir = entry.open(DirectoryFallback::Disabled).await?;
            dump_directory_into(&dir, &path, out).await?;
        }
    }

    Ok(())
}
