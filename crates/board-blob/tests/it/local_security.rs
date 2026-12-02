#![cfg(unix)]
#![expect(
    clippy::expect_used,
    reason = "security tests must fail on broken fixtures"
)]

use std::{
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use board_blob::{BlobError, BlobKey, BlobStore, LocalBlobStore};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};

async fn open_store(root: &Path) -> Result<LocalBlobStore, BlobError> {
    LocalBlobStore::open(root).await
}

fn key(digest: &str) -> BlobKey {
    format!("sha256/{digest}").parse().expect("valid test key")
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
    fs::write(&outside, b"outside-id").expect("write outside store id");
    symlink(&outside, root.join("store_id")).expect("create store id symlink");

    assert!(matches!(
        store.read_store_id().await,
        Err(BlobError::Corrupt(_))
    ));
    assert!(matches!(
        store.write_store_id("new-id").await,
        Err(BlobError::Corrupt(_))
    ));
    assert_eq!(
        fs::read(outside).expect("read outside store id"),
        b"outside-id"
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
