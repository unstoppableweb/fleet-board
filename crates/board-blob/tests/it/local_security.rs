#![cfg(unix)]
#![expect(
    clippy::expect_used,
    reason = "security tests must fail on broken fixtures"
)]

use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::{Duration, SystemTime},
};

use board_blob::{
    BlobError, BlobKey, BlobStore, LocalBlobStore, Marker, after_leaf_check, after_marker_parse,
    directory_syncs, fail_directory_sync, fail_marker_sync, last_directory_sync, links_unsupported,
    shard_reads, short_marker_write, sync_clock,
};
use board_core::StoreId;
use nix::{sys::stat::Mode, unistd::mkfifo};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn open_store(root: &Path) -> Result<LocalBlobStore, BlobError> {
    LocalBlobStore::open(root).await
}

fn key(digest: &str) -> BlobKey {
    format!("sha256/{digest}").parse().expect("valid test key")
}

fn blob_path(root: &Path, key: &BlobKey) -> PathBuf {
    root.join("sha256")
        .join(&key.as_str()[7..9])
        .join(&key.as_str()[7..])
}

async fn publish_bytes(store: &dyn BlobStore, mut bytes: &[u8]) -> Result<BlobKey, BlobError> {
    let staged = store.stage(&mut bytes, 1024).await?;
    Ok(store.publish(staged).await?.key)
}

async fn publish_in_two_shards(store: &dyn BlobStore) -> Result<[BlobKey; 2], BlobError> {
    let first = publish_bytes(store, &[u8::MAX]).await?;
    for byte in (0..u8::MAX).rev() {
        let next = publish_bytes(store, &[byte]).await?;
        if first.as_str()[7..9] != next.as_str()[7..9] {
            let mut blobs = [first, next];
            blobs.sort_unstable();
            return Ok(blobs);
        }
    }
    Err(BlobError::Internal("need two shards".to_owned()))
}

#[tokio::test]
async fn pin_operations_use_the_open_root() -> Result<(), Box<dyn std::error::Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let detached = directory.path().join("detached");
    let other_root = directory.path().join("other");
    let store = open_store(&root).await?;
    let other_store = open_store(&other_root).await?;
    let owner = StoreId::new();
    let other_owner = StoreId::new();
    other_store.write_store_id(other_owner).await?;
    let other_bytes = b"other root object";
    let mut keys = Vec::new();
    for bytes in [b"one", b"two", b"six"] {
        let blob = publish_bytes(&store, bytes).await?;
        assert_eq!(publish_bytes(&other_store, bytes).await?, blob);
        fs::write(blob_path(&other_root, &blob), other_bytes)?;
        keys.push(blob);
    }
    publish_bytes(&other_store, b"other root entry").await?;
    let stage = store.stage(&mut b"staged object".as_slice(), 1024).await?;
    let stage_name = fs::read_dir(root.join("staging"))?
        .next()
        .ok_or("staging entry is absent")??
        .file_name();
    fs::write(other_root.join("staging").join(&stage_name), other_bytes)?;

    let pin = store.pin_root().await?;
    fs::rename(&root, &detached)?;
    fs::rename(&other_root, &root)?;
    assert_eq!(pin.read_store_id().await?, None);
    pin.write_store_id(owner).await?;
    assert_eq!(pin.read_store_id().await?, Some(owner));
    pin.write_store_id(owner).await?;
    assert!(matches!(
        pin.write_store_id(other_owner).await,
        Err(BlobError::Corrupt(_))
    ));
    let mut expected = keys.clone();
    expected.sort_unstable();
    let page = pin.list(None, 1).await?;
    assert_eq!(page.as_slice(), &expected[..1]);
    assert_eq!(pin.list(page.last(), 20).await?.as_slice(), &expected[1..]);
    assert_eq!(pin.stat(&keys[0]).await?.size, 3);

    let published = pin.publish(stage).await?;
    assert_eq!(
        fs::read(blob_path(&detached, &published.key))?,
        b"staged object"
    );
    assert!(!blob_path(&root, &published.key).exists());
    assert_eq!(
        fs::read(root.join("staging").join(stage_name))?,
        other_bytes
    );

    pin.delete(&keys[0]).await?;
    assert_eq!(pin.delete_many(&keys[1..2]).await?, 1);
    let link_key = key(&"f".repeat(64));
    fs::create_dir_all(detached.join("sha256/ff"))?;
    let link = blob_path(&detached, &link_key);
    symlink(blob_path(&root, &keys[2]), &link)?;
    assert!(matches!(
        pin.delete_many(std::slice::from_ref(&link_key)).await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        pin.delete(&link_key).await,
        Err(BlobError::Corrupt(_))
    ));
    pin.delete(&keys[2]).await?;
    assert_eq!(pin.list(None, 20).await?, vec![published.key]);

    for blob in &keys {
        assert!(!blob_path(&detached, blob).exists());
        assert_eq!(fs::read(blob_path(&root, blob))?, other_bytes);
    }
    assert!(fs::symlink_metadata(link)?.file_type().is_symlink());
    assert_eq!(
        fs::read(detached.join("store_id"))?,
        owner.to_string().as_bytes()
    );
    assert_eq!(
        fs::read(root.join("store_id"))?,
        other_owner.to_string().as_bytes()
    );
    Ok(())
}

#[tokio::test]
async fn a_delete_of_a_missing_blob_syncs_its_directory() -> Result<(), Box<dyn std::error::Error>>
{
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let blob = publish_bytes(&store, b"blob to delete").await?;
    let objects = root.join("sha256");
    let shard = objects.join(&blob.as_str()[7..9]);

    let before = directory_syncs(&shard);
    store.delete(&blob).await?;
    let synced = directory_syncs(&shard) - before;
    assert_eq!(synced, 1, "a removed blob syncs its shard once");

    for (path, label) in [
        (&shard, "a missing leaf syncs its shard"),
        (&objects, "a missing shard syncs the objects directory"),
        (&root, "a missing objects directory syncs the root"),
    ] {
        let before = directory_syncs(path);
        let root_before = directory_syncs(&root);
        store.delete(&blob).await?;
        assert_eq!(directory_syncs(path) - before, 1, "{label}");
        if path == &objects {
            assert_eq!(directory_syncs(&root) - root_before, 1);
        }

        let before = directory_syncs(path);
        assert_eq!(store.delete_many(std::slice::from_ref(&blob)).await?, 0);
        assert_eq!(directory_syncs(path) - before, 1, "{label}");

        if path != &root {
            fs::remove_dir(path)?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn a_batch_syncs_the_objects_directory_after_a_later_missing_shard() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let mut blobs = Vec::<BlobKey>::new();
    for index in 0..=u8::MAX {
        let blob = publish_bytes(&store, &[index]).await?;
        if blobs
            .iter()
            .any(|seen| seen.as_str()[7..9] == blob.as_str()[7..9])
        {
            continue;
        }
        blobs.push(blob);
        if blobs.len() == 3 {
            break;
        }
    }
    blobs.sort_unstable();
    let [first, middle, last]: [BlobKey; 3] = blobs.try_into().map_err(|_| "need three shards")?;
    let first_leaf = blob_path(&root, &first);
    fs::remove_dir_all(first_leaf.parent().ok_or("first shard path")?)?;

    let last_leaf = blob_path(&root, &last);
    let hook_clock = Arc::new(AtomicU64::new(0));
    let clock = Arc::clone(&hook_clock);
    after_leaf_check(&middle.as_str()[7..], move || {
        let shard = last_leaf.parent().expect("last shard path");
        assert!(fs::remove_dir_all(shard).is_ok(), "remove the last shard");
        clock.store(sync_clock(), Ordering::Relaxed);
    });

    let objects = root.join("sha256");
    let before = directory_syncs(&objects);
    assert_eq!(store.delete_many(&[first, middle, last]).await?, 1);
    assert!(last_directory_sync(&objects) > hook_clock.load(Ordering::Relaxed));
    assert_eq!(directory_syncs(&objects) - before, 1);
    assert!(last_directory_sync(&root) > hook_clock.load(Ordering::Relaxed));
    Ok(())
}

#[tokio::test]
async fn a_failed_directory_sync_is_unavailable_not_absent() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    publish_bytes(&store, b"blob to keep").await?;
    let missing = key(&"f".repeat(64));

    fail_directory_sync(&root.join("sha256"));
    assert!(matches!(
        store.delete(&missing).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(store.delete(&missing).await, Ok(()));
    Ok(())
}

#[tokio::test]
async fn a_leaf_that_vanishes_before_its_unlink_still_syncs_its_shard() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let single = publish_bytes(&store, b"leaf one").await?;
    let bulk = publish_bytes(&store, b"leaf two").await?;
    for (blob, many) in [(single, false), (bulk, true)] {
        let shard = root.join("sha256").join(&blob.as_str()[7..9]);
        let leaf = blob_path(&root, &blob);
        after_leaf_check(&blob.as_str()[7..], move || {
            assert!(fs::remove_file(leaf).is_ok(), "remove the blob file");
        });

        let before = directory_syncs(&shard);
        if many {
            assert_eq!(store.delete_many(std::slice::from_ref(&blob)).await?, 0);
        } else {
            store.delete(&blob).await?;
        }
        assert!(
            directory_syncs(&shard) > before,
            "the delete syncs the shard"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_leaf_found_absent_syncs_every_level() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let [first, second] = publish_in_two_shards(&store).await?;
    let objects = root.join("sha256");

    for (blob, many) in [(first, false), (second, true)] {
        let leaf = blob_path(&root, &blob);
        let hook_clock = Arc::new(AtomicU64::new(0));
        let clock = Arc::clone(&hook_clock);
        after_leaf_check(&blob.as_str()[7..], move || {
            let shard = leaf.parent().expect("shard path");
            assert!(fs::remove_dir_all(shard).is_ok(), "remove the shard");
            clock.store(sync_clock(), Ordering::Relaxed);
        });

        if many {
            store.delete_many(std::slice::from_ref(&blob)).await?;
        } else {
            store.delete(&blob).await?;
        }
        let clock = hook_clock.load(Ordering::Relaxed);
        assert!(last_directory_sync(&objects) > clock);
        assert!(last_directory_sync(&root) > clock);
    }
    Ok(())
}

#[tokio::test]
async fn refuses_symlinked_root_and_required_directories() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let real = directory.path().join("real");
    fs::create_dir(&real).expect("create real root");
    let linked_root = directory.path().join("linked-root");
    symlink(&real, &linked_root).expect("create root symlink");
    assert!(matches!(
        open_store(&linked_root).await,
        Err(BlobError::Corrupt(_))
    ));

    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    fs::rename(&root, directory.path().join("detached")).expect("move blob root");
    symlink(&real, &root).expect("create root symlink");
    assert!(matches!(store.pin_root().await, Err(BlobError::Corrupt(_))));

    for child in ["staging", "sha256"] {
        let root = directory.path().join(format!("root-{child}"));
        fs::create_dir(&root).expect("create test root");
        let target = directory.path().join(format!("target-{child}"));
        fs::create_dir(&target).expect("create symlink target");
        symlink(&target, root.join(child)).expect("create child symlink");
        assert!(
            matches!(open_store(&root).await, Err(BlobError::Corrupt(_))),
            "child: {child}"
        );
    }
}

#[tokio::test]
async fn refuses_symlinked_shard_and_symlink_objects() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let digest = format!("ab{}", "0".repeat(62));
    let object_key = key(&digest);
    let target = directory.path().join("outside-shard");
    fs::create_dir(&target).expect("create outside shard");
    symlink(target, root.join("sha256").join("ab")).expect("create shard symlink");
    assert!(matches!(
        store.stat(&object_key).await,
        Err(BlobError::Corrupt(_))
    ));
    let pin = store.pin_root().await.expect("open blob root");
    assert!(matches!(
        pin.stat(&object_key).await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        pin.delete(&object_key).await,
        Err(BlobError::Corrupt(_))
    ));

    fs::remove_file(root.join("sha256").join("ab")).expect("remove shard symlink");
    fs::create_dir(root.join("sha256").join("ab")).expect("create real shard");
    let content = b"replace object with symlink";
    let mut body = content.as_slice();
    let reference = store
        .publish(store.stage(&mut body, 1024).await.expect("stage body"))
        .await
        .expect("publish body");
    let object_path = root
        .join("sha256")
        .join(&reference.key.as_str()[7..9])
        .join(&reference.key.as_str()[7..]);
    fs::remove_file(&object_path).expect("remove object");
    let outside = directory.path().join("outside-file");
    fs::write(&outside, b"outside").expect("write outside file");
    symlink(outside, &object_path).expect("replace object with symlink");
    assert!(matches!(
        store.get(&reference.key).await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        store.stat(&reference.key).await,
        Err(BlobError::Corrupt(_))
    ));
}

#[tokio::test]
async fn list_skips_unexpected_entries_and_continues() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let mut body = b"listed despite junk".as_slice();
    let reference = store
        .publish(store.stage(&mut body, 1024).await.expect("stage body"))
        .await
        .expect("publish body");

    let objects = root.join("sha256");
    fs::write(objects.join(".DS_Store"), b"unexpected metadata file")
        .expect("create unexpected file");
    let real_shard = &reference.key.as_str()[7..9];
    let unexpected_shard = (0_u16..=u16::from(u8::MAX))
        .map(|value| format!("{value:02x}"))
        .find(|shard| shard.as_str() != real_shard)
        .expect("find another shard name");
    let outside_shard = directory.path().join("outside-shard");
    fs::create_dir(&outside_shard).expect("create outside shard");
    symlink(&outside_shard, objects.join(unexpected_shard)).expect("create shard symlink");

    let mut unexpected_digest = format!("{}{}", real_shard, "0".repeat(62));
    if unexpected_digest == reference.key.as_str()[7..] {
        unexpected_digest = format!("{}{}", real_shard, "1".repeat(62));
    }
    let outside_object = directory.path().join("outside-object");
    fs::write(&outside_object, b"outside").expect("write outside object");
    symlink(
        &outside_object,
        objects.join(real_shard).join(unexpected_digest),
    )
    .expect("create object symlink");

    assert_eq!(
        store.list(None, 10).await.expect("list valid blobs"),
        vec![reference.key]
    );
}

#[tokio::test]
async fn a_listing_skips_an_inaccessible_shard() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let [first, second] = publish_in_two_shards(&store).await?;
    let leaf = blob_path(&root, &first);
    let shard = leaf.parent().ok_or("shard path")?;

    fs::set_permissions(shard, fs::Permissions::from_mode(0o000))?;
    let listed = store.list(None, 100).await;
    fs::set_permissions(shard, fs::Permissions::from_mode(0o700))?;

    let listed = listed?;
    assert!(listed.contains(&second));
    assert!(!listed.contains(&first));
    Ok(())
}

#[tokio::test]
async fn a_listing_reports_a_skipped_shard() -> TestResult {
    check_skipped_shard(0o000).await
}

#[tokio::test]
async fn a_listing_skips_a_shard_without_search_access() -> TestResult {
    check_skipped_shard(0o600).await
}

async fn check_skipped_shard(mode: u32) -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let [first, second] = publish_in_two_shards(&store).await?;
    let pinned = store.pin_root().await?;
    let leaf = blob_path(&root, &first);
    let shard = leaf.parent().ok_or("shard path")?;

    fs::set_permissions(shard, fs::Permissions::from_mode(mode))?;
    let page = pinned.list_page(None, 100).await;
    fs::set_permissions(shard, fs::Permissions::from_mode(0o700))?;

    let page = page?;
    assert_eq!(page.keys, vec![second]);
    assert!(page.skipped);
    assert!(!pinned.list_page(None, 100).await?.skipped);
    Ok(())
}

#[tokio::test]
async fn a_group_listing_reads_every_shard_once() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let mut published = Vec::new();
    let mut shards = BTreeSet::new();
    for byte in 0..=u8::MAX {
        let key = publish_bytes(&store, &[byte]).await?;
        shards.insert(key.as_str()[7..9].to_owned());
        published.push(key);
        if shards.len() == 3 {
            break;
        }
    }

    let pinned = store.pin_root().await?;
    let before = shard_reads(&root);
    let mut shards = shards.into_iter();
    let mut groups = Vec::new();
    let mut after = None;
    loop {
        let page = pinned.list_group(after.as_ref()).await?;
        assert!(!page.skipped);
        assert_eq!(page.unexpected, 0);
        let Some(last) = page.keys.last() else {
            break;
        };
        let shard = shards.next().ok_or("extra group")?;
        assert!(page.keys.is_sorted());
        for key in &page.keys {
            assert_eq!(&key.as_str()[7..9], shard.as_str());
        }
        after = Some(last.clone());
        groups.push(page.keys);
    }

    assert_eq!(groups.len(), 3);
    published.sort_unstable();
    assert_eq!(groups.into_iter().flatten().collect::<Vec<_>>(), published);
    assert_eq!(shard_reads(&root) - before, 3);
    Ok(())
}

#[tokio::test]
async fn a_group_listing_counts_entries_that_are_not_blobs() -> TestResult {
    let digest = "ab".repeat(32);
    let leaf = format!("ab/{digest}");
    for (entry, directory) in [
        ("zz/stray", false),
        ("ab/notahash", false),
        (leaf.as_str(), true),
        ("ab", false),
    ] {
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("blobs");
        let store = open_store(&root).await?;
        let entry = root.join("sha256").join(entry);
        if directory {
            fs::create_dir_all(&entry)?;
        } else {
            fs::create_dir_all(entry.parent().ok_or("the entry needs a parent")?)?;
            fs::write(&entry, b"not a blob")?;
        }
        let page = store.pin_root().await?.list_group(None).await?;
        assert_eq!(page.keys, Vec::<BlobKey>::new());
        assert!(!page.skipped);
        assert!(page.unexpected > 0);
    }
    Ok(())
}

#[tokio::test]
async fn a_group_listing_keeps_scanning_after_an_unreadable_shard() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let unreadable = root.join("sha256/00");
    let later = root.join("sha256/ab");
    fs::create_dir(&unreadable)?;
    fs::create_dir(&later)?;
    fs::write(later.join("stray"), b"This is not a blob.")?;
    let pinned = store.pin_root().await?;

    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000))?;
    let page = pinned.list_group(None).await;
    fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o700))?;

    let page = page?;
    assert!(page.skipped);
    assert!(page.unexpected > 0);
    Ok(())
}

#[tokio::test]
async fn a_group_listing_counts_unexpected_entries_after_a_skipped_lookup() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let shard = root.join("sha256/00");
    fs::create_dir(&shard)?;
    // The stray entry is in a later shard, which the listing reads after
    // the failed lookups.
    fs::create_dir(root.join("sha256/ab"))?;
    fs::write(root.join("sha256/ab/stray"), b"Not a blob.")?;
    fs::write(shard.join("00".repeat(32)), b"First leaf.")?;
    fs::write(
        shard.join(format!("00{}", "11".repeat(31))),
        b"Second leaf.",
    )?;
    let pinned = store.pin_root().await?;

    fs::set_permissions(&shard, fs::Permissions::from_mode(0o400))?;
    let page = pinned.list_group(None).await;
    fs::set_permissions(&shard, fs::Permissions::from_mode(0o700))?;

    let page = page?;
    assert!(page.skipped);
    assert!(page.unexpected > 0);
    Ok(())
}

#[tokio::test]
async fn a_group_listing_reports_an_inaccessible_shard() -> TestResult {
    if nix::unistd::geteuid().is_root() {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let [first, second] = publish_in_two_shards(&store).await?;
    let pinned = store.pin_root().await?;
    let leaf = blob_path(&root, &first);
    let shard = leaf.parent().ok_or("shard path")?;

    fs::set_permissions(shard, fs::Permissions::from_mode(0o000))?;
    let page = pinned.list_group(None).await;
    fs::set_permissions(shard, fs::Permissions::from_mode(0o700))?;

    let page = page?;
    assert!(page.skipped);
    assert_eq!(page.keys.as_slice(), std::slice::from_ref(&second));

    let page = pinned.list_group(None).await?;
    assert!(!page.skipped);
    assert_eq!(page.keys, vec![first]);
    let page = pinned.list_group(page.keys.last()).await?;
    assert!(!page.skipped);
    assert_eq!(page.keys, vec![second]);
    let page = pinned.list_group(page.keys.last()).await?;
    assert!(!page.skipped);
    assert_eq!(page.keys, Vec::<BlobKey>::new());
    Ok(())
}

#[tokio::test]
async fn publish_replaces_same_size_damaged_object() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let content = b"restore correct blob bytes";
    let mut first_body = content.as_slice();
    let first = store
        .publish(
            store
                .stage(&mut first_body, 1024)
                .await
                .expect("stage body"),
        )
        .await
        .expect("publish body");
    let object_path = root
        .join("sha256")
        .join(&first.key.as_str()[7..9])
        .join(&first.key.as_str()[7..]);
    let mut damaged = content.to_vec();
    damaged[0] ^= 1;
    fs::write(&object_path, damaged).expect("damage stored blob");

    let mut second_body = content.as_slice();
    store
        .publish(
            store
                .stage(&mut second_body, 1024)
                .await
                .expect("stage body"),
        )
        .await
        .expect("replace damaged blob");
    let mut object = store.get(&first.key).await.expect("get repaired blob");
    let mut actual = Vec::new();
    object
        .reader
        .read_to_end(&mut actual)
        .await
        .expect("read repaired blob");
    assert_eq!(actual, content);
}

#[tokio::test]
async fn local_copy_rejects_same_size_corruption_and_removes_the_copy() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let content = b"local hard-link integrity check";
    let mut body = content.as_slice();
    let reference = store
        .publish(store.stage(&mut body, 1024).await.expect("stage body"))
        .await
        .expect("publish body");
    let source = root
        .join("sha256")
        .join(&reference.key.as_str()[7..9])
        .join(&reference.key.as_str()[7..]);
    let mut damaged = content.to_vec();
    damaged[0] ^= 1;
    fs::write(source, damaged).expect("damage stored blob");

    let destination = tempfile::tempdir().expect("copy destination");
    assert!(matches!(
        store.copy_to_dir(&reference.key, destination.path()).await,
        Err(BlobError::Corrupt(_))
    ));
    let copied_path = destination
        .path()
        .join("sha256")
        .join(&reference.key.as_str()[7..9])
        .join(&reference.key.as_str()[7..]);
    assert!(!copied_path.exists());
}

#[tokio::test]
async fn store_id_refuses_symlinks() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let outside = directory.path().join("outside-store-id");
    let marker = root.join("store_id");
    let id = StoreId::new();
    let contents = id.to_string();
    fs::write(&outside, &contents).expect("write outside store id");
    symlink(&outside, &marker).expect("create store id symlink");

    assert!(matches!(
        store.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        store.write_store_id(id).await,
        Err(BlobError::Corrupt(_))
    ));
    assert_eq!(
        fs::read(&outside).expect("read outside store id"),
        contents.as_bytes()
    );
    assert_eq!(fs::read_link(marker).expect("read marker link"), outside);
}

#[tokio::test]
async fn store_id_requires_an_open_root() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    fs::rename(&root, directory.path().join("other-root")).expect("move blob root");

    assert!(store.read_store_id().await.is_err());
    assert!(store.write_store_id(StoreId::new()).await.is_err());
    assert!(matches!(
        store.pin_root().await,
        Err(BlobError::Unavailable(_))
    ));
    assert!(!root.exists());
}

#[tokio::test]
async fn store_id_refuses_noncanonical_markers() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let marker = root.join("store_id");
    let id = StoreId::new();
    let canonical = id.to_string();
    let spaced = format!(" {canonical}\n");
    let other_prefix = canonical.replacen(StoreId::PREFIX, "tsk_", 1);
    let cases: [(&str, &[u8]); 7] = [
        ("empty marker", b""),
        ("marker with whitespace", spaced.as_bytes()),
        (
            "marker with uppercase letters",
            b"dbs_A0000000000000000000000000",
        ),
        ("marker with a different prefix", other_prefix.as_bytes()),
        ("marker with a short id", b"dbs_0"),
        ("marker with invalid UTF-8", b"\xff"),
        ("marker over the byte limit", &[b'x'; 129]),
    ];
    for (label, contents) in cases {
        fs::write(&marker, contents).expect("write marker fixture");
        assert!(store.read_store_id().await.is_err(), "{label}");
        assert!(store.write_store_id(id).await.is_err(), "{label}");
        assert_eq!(
            fs::read(&marker).expect("read marker fixture"),
            contents,
            "{label}"
        );
    }
}

#[tokio::test]
async fn a_marker_installs_without_hard_links() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let id = StoreId::new();

    links_unsupported(&root, 2);
    pinned.write_store_id(id).await?;
    assert_eq!(pinned.read_store_id().await?, Some(id));
    assert_eq!(fs::read_to_string(root.join("store_id"))?, id.to_string());
    for entry in fs::read_dir(&root)? {
        let name = entry?.file_name();
        assert!(!name.as_encoded_bytes().starts_with(b".store_id."));
    }

    assert!(pinned.write_store_id(StoreId::new()).await.is_err());
    assert_eq!(pinned.read_store_id().await?, Some(id));
    links_unsupported(&root, 0);
    Ok(())
}

#[tokio::test]
async fn a_matching_marker_is_synced_before_it_is_trusted() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let id = StoreId::new();

    links_unsupported(&root, 1);
    fail_marker_sync(&root);
    assert!(matches!(
        pinned.write_store_id(id).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(fs::read_to_string(root.join("store_id"))?, id.to_string());
    assert_eq!(pinned.read_store_id().await?, Some(id));
    for entry in fs::read_dir(&root)? {
        let name = entry?.file_name();
        assert!(!name.as_encoded_bytes().starts_with(b".store_id."));
    }
    fail_marker_sync(&root);
    assert!(matches!(
        pinned.write_store_id(id).await,
        Err(BlobError::Unavailable(_))
    ));
    assert_eq!(pinned.write_store_id(id).await, Ok(()));
    Ok(())
}

#[tokio::test]
async fn a_short_marker_write_removes_the_marker() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let id = StoreId::new();

    links_unsupported(&root, 1);
    short_marker_write(&root);
    assert!(pinned.write_store_id(id).await.is_err());
    assert!(!root.join("store_id").exists());
    assert_eq!(pinned.read_store_id().await?, None);
    for entry in fs::read_dir(&root)? {
        let name = entry?.file_name();
        assert!(!name.as_encoded_bytes().starts_with(b".store_id."));
    }
    Ok(())
}

#[tokio::test]
async fn confirm_marker_does_not_install() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let marker = root.join("store_id");
    let id = StoreId::new();

    assert_eq!(pinned.confirm_marker(id).await?, Marker::Absent);
    assert!(!marker.exists());
    pinned.install_marker(id).await?;
    assert_eq!(pinned.confirm_marker(id).await?, Marker::Present(id));
    fail_marker_sync(&root);
    assert!(matches!(
        pinned.confirm_marker(id).await,
        Err(BlobError::Unavailable(_))
    ));

    fs::write(&marker, b"")?;
    assert_eq!(
        pinned.confirm_marker(id).await?,
        Marker::Empty { fresh: true }
    );
    fs::File::options()
        .write(true)
        .open(&marker)?
        .set_modified(SystemTime::now() - Duration::from_secs(60))?;
    assert_eq!(
        pinned.confirm_marker(id).await?,
        Marker::Empty { fresh: false }
    );
    Ok(())
}

#[tokio::test]
async fn a_foreign_marker_is_not_synced() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let marker = root.join("store_id");
    let own_id = StoreId::new();
    let foreign_id = StoreId::new();

    fs::write(&marker, foreign_id.to_string())?;
    fail_marker_sync(&root);
    assert_eq!(
        pinned.confirm_marker(own_id).await?,
        Marker::Present(foreign_id)
    );
    fs::write(&marker, own_id.to_string())?;
    assert!(matches!(
        pinned.confirm_marker(own_id).await,
        Err(BlobError::Unavailable(_))
    ));
    Ok(())
}

#[tokio::test]
async fn confirm_marker_syncs_the_descriptor_it_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let marker = root.join("store_id");
    let id = StoreId::new();
    pinned.write_store_id(id).await?;

    let marker_to_replace = marker.clone();
    after_marker_parse(&root, move || {
        fs::remove_file(&marker_to_replace)
            .and_then(|()| symlink("missing", &marker_to_replace))
            .unwrap_or_else(|error| panic!("could not replace the marker: {error}"));
    });
    assert_eq!(pinned.confirm_marker(id).await?, Marker::Present(id));
    assert!(fs::symlink_metadata(marker)?.file_type().is_symlink());
    Ok(())
}

#[tokio::test]
async fn a_short_or_empty_marker_is_not_an_owner() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    let pinned = store.pin_root().await?;
    let marker = root.join("store_id");
    let id = StoreId::new().to_string();

    fs::write(&marker, b"")?;
    assert!(matches!(
        pinned.read_store_id().await,
        Err(BlobError::Unavailable(_))
    ));
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
    fs::File::options()
        .write(true)
        .open(&marker)?
        .set_modified(old)?;
    assert!(matches!(
        pinned.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    fs::write(&marker, &id.as_bytes()[..id.len() / 2])?;
    assert!(matches!(
        pinned.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    Ok(())
}

#[tokio::test]
async fn store_id_requires_a_regular_file() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let marker = root.join("store_id");
    fs::create_dir(&marker).expect("create marker directory");
    let id = StoreId::new();

    assert!(matches!(
        store.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        store.write_store_id(id).await,
        Err(BlobError::Corrupt(_))
    ));
    fs::remove_dir(&marker).expect("remove marker directory");
    mkfifo(&marker, Mode::S_IRUSR | Mode::S_IWUSR).expect("create marker pipe");
    assert!(matches!(
        store.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        store.write_store_id(id).await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(
        fs::symlink_metadata(marker)
            .expect("read marker metadata")
            .file_type()
            .is_fifo()
    );
}

#[tokio::test]
async fn store_id_accepts_one_value() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    let marker = root.join("store_id");
    let first = StoreId::new();
    let second = StoreId::new();

    let (first_result, second_result) =
        tokio::join!(store.write_store_id(first), store.write_store_id(second));
    let (owner, other) = match (first_result, second_result) {
        (Ok(()), Err(BlobError::Corrupt(_))) => (first, second),
        (Err(BlobError::Corrupt(_)), Ok(())) => (second, first),
        results => panic!("expected one owner: {results:?}"),
    };
    assert_eq!(
        store.read_store_id().await.expect("read marker"),
        Some(owner)
    );
    let inode = fs::metadata(&marker).expect("read marker metadata").ino();
    store
        .write_store_id(owner)
        .await
        .expect("confirm marker owner");
    assert!(matches!(
        store.write_store_id(other).await,
        Err(BlobError::Corrupt(_))
    ));
    assert_eq!(
        fs::metadata(&marker).expect("read marker metadata").ino(),
        inode
    );
    assert_eq!(
        fs::read(&marker).expect("read marker bytes"),
        owner.to_string().as_bytes()
    );
}

#[test]
fn rejects_malformed_and_traversal_looking_keys() {
    let valid_digest = "a".repeat(64);
    for input in [
        "",
        "../secret",
        "sha256/..",
        "sha256/../secret",
        "sha256//a",
        "sha256/ABCDEF0000000000000000000000000000000000000000000000000000000000",
        "sha512/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "sha256/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        "sha256/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/extra",
    ] {
        assert!(input.parse::<BlobKey>().is_err(), "input: {input:?}");
    }
    let key = format!("sha256/{valid_digest}")
        .parse::<BlobKey>()
        .expect("valid test key");
    let encoded = serde_json::to_string(&key).expect("serialize blob key");
    assert_eq!(encoded, format!("\"{key}\""));
    assert_eq!(
        serde_json::from_str::<BlobKey>(&encoded).expect("deserialize blob key"),
        key
    );
}

#[tokio::test]
async fn over_cap_and_cancelled_stages_leave_nothing_behind() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = Arc::new(open_store(&root).await.expect("open blob store"));
    let mut too_large = b"over the limit".as_slice();
    assert!(matches!(
        store.stage(&mut too_large, 4).await,
        Err(BlobError::TooLarge { limit: 4 })
    ));
    assert_eq!(
        fs::read_dir(root.join("staging"))
            .expect("read staging")
            .count(),
        0
    );
    assert_eq!(
        store.list(None, 10).await.expect("list blobs"),
        Vec::<BlobKey>::new()
    );

    let mut abandoned_body = b"drop staged bytes".as_slice();
    let abandoned = store
        .stage(&mut abandoned_body, 1024)
        .await
        .expect("stage abandoned bytes");
    drop(abandoned);
    assert_eq!(
        fs::read_dir(root.join("staging"))
            .expect("read staging after drop")
            .count(),
        0
    );

    let (sender, receiver) = tokio::sync::oneshot::channel();
    let task_store = Arc::clone(&store);
    let task = tokio::spawn(async move {
        let mut body = PausingReader {
            sender: Some(sender),
            sent: false,
        };
        task_store.stage(&mut body, 100).await
    });
    receiver.await.expect("stage started reading");
    task.abort();
    let _ = task.await;
    assert_eq!(
        fs::read_dir(root.join("staging"))
            .expect("read staging after cancel")
            .count(),
        0
    );
}

#[tokio::test]
async fn files_and_directories_have_private_modes_and_open_clears_staging() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path().join("blobs");
    let store = open_store(&root).await.expect("open blob store");
    for path in [root.clone(), root.join("staging"), root.join("sha256")] {
        assert_eq!(
            fs::metadata(path).expect("directory metadata").mode() & 0o777,
            0o700
        );
    }

    let mut body = b"permissions".as_slice();
    let staged = store.stage(&mut body, 1024).await.expect("stage body");
    let stage_path = fs::read_dir(root.join("staging"))
        .expect("read staging")
        .next()
        .expect("staged entry")
        .expect("read staged entry")
        .path();
    assert_eq!(
        fs::metadata(stage_path).expect("staged metadata").mode() & 0o777,
        0o600
    );
    let reference = store.publish(staged).await.expect("publish body");
    let shard = root.join("sha256").join(&reference.key.as_str()[7..9]);
    assert_eq!(
        fs::metadata(&shard).expect("shard metadata").mode() & 0o777,
        0o700
    );
    let object = shard.join(&reference.key.as_str()[7..]);
    assert_eq!(
        fs::metadata(object).expect("object metadata").mode() & 0o777,
        0o600
    );

    let stale = root.join("staging").join("interrupted-upload");
    fs::write(stale, b"stale").expect("write stale staging file");
    let stale_directory = root.join("staging").join("interrupted-directory");
    fs::create_dir(&stale_directory).expect("create stale staging directory");
    fs::write(stale_directory.join("partial"), b"partial").expect("write nested stale file");
    drop(store);
    let _reopened = open_store(&root).await.expect("reopen blob store");
    assert_eq!(
        fs::read_dir(root.join("staging"))
            .expect("read cleaned staging")
            .count(),
        0
    );
}

struct PausingReader {
    sender: Option<tokio::sync::oneshot::Sender<()>>,
    sent: bool,
}

impl AsyncRead for PausingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.sent {
            let _ = context;
            return Poll::Pending;
        }
        buffer.put_slice(b"x");
        this.sent = true;
        if let Some(sender) = this.sender.take() {
            let _ = sender.send(());
        }
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn a_group_listing_goes_on_after_a_shard_open_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path().join("blobs");
    let store = open_store(&root).await?;
    fs::create_dir(root.join("sha256/00"))?;
    fs::create_dir(root.join("sha256/ab"))?;
    fs::write(root.join("sha256/ab/stray"), b"Not a blob.")?;
    board_blob::fail_next_shard_open(&root, "00");
    let page = store.pin_root().await?.list_group(None).await?;
    assert!(page.skipped);
    assert!(page.unexpected > 0);
    Ok(())
}
