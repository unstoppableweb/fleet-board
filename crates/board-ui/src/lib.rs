//! The web UI, built from web/ and embedded as static assets the daemon serves (ARCHITECTURE §8.2).

/// One embedded UI asset and the metadata needed to serve it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    /// The uncompressed asset bytes.
    pub bytes: &'static [u8],
    /// The MIME type sent with the asset.
    pub content_type: &'static str,
    /// A strong entity tag for the asset bytes.
    pub etag: &'static str,
    /// Whether the asset can be cached as immutable content.
    pub immutable: bool,
}

/// One row of the embedded asset table (`build.rs` generates the table).
/// Public only for [`test_support`]; not API.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    /// URL path relative to the distribution directory.
    pub path: &'static str,
    /// The uncompressed asset bytes.
    pub bytes: &'static [u8],
    /// The MIME type sent with the asset.
    pub content_type: &'static str,
    /// A strong entity tag for the asset bytes.
    pub etag: &'static str,
    /// Whether the asset can be cached as immutable content.
    pub immutable: bool,
}

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

/// Looks up an asset by its path relative to the UI distribution directory.
pub fn asset(path: &str) -> Option<Asset> {
    lookup(ASSETS, path).map(to_asset)
}

/// Returns the embedded index page, or the build fallback.
pub fn index() -> Asset {
    match lookup(ASSETS, "index.html") {
        Some(entry) => to_asset(entry),
        None => to_asset(&FALLBACK),
    }
}

/// Returns whether this binary embeds a built web UI.
pub const fn is_built() -> bool {
    IS_BUILT
}

/// Iterates over the embedded assets in URL-path order.
pub fn assets() -> impl Iterator<Item = (&'static str, Asset)> {
    ASSETS.iter().map(|entry| (entry.path, to_asset(entry)))
}

fn lookup<'a>(entries: &'a [Entry], path: &str) -> Option<&'a Entry> {
    entries
        .binary_search_by(|entry| entry.path.cmp(path))
        .ok()
        .map(|index| &entries[index])
}

fn to_asset(entry: &Entry) -> Asset {
    Asset {
        bytes: entry.bytes,
        content_type: entry.content_type,
        etag: entry.etag,
        immutable: entry.immutable,
    }
}

/// Crate internals for the workspace's integration tests (`board-http`'s
/// `tests/http.rs` holds this crate's tests, so the crate links no test
/// binary of its own; docs/agents/rust.md "Test binaries"). Not API. Built
/// only with the `test-support` feature, which only dev-dependencies enable.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    pub use super::Entry;

    /// The embedded asset table, sorted by path.
    pub fn entries() -> &'static [Entry] {
        super::ASSETS
    }

    /// Looks `path` up in a sorted table, as [`super::asset`] does.
    pub fn lookup<'a>(entries: &'a [Entry], path: &str) -> Option<&'a Entry> {
        super::lookup(entries, path)
    }

    /// The servable view of a table row.
    pub fn to_asset(entry: &Entry) -> super::Asset {
        super::to_asset(entry)
    }
}
