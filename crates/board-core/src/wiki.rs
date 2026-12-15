//! Domain values for wiki paths and limits.

use serde::{Deserialize, Serialize};

use crate::{CoreError, id::WikiPageId, limits, text::validated_string};

validated_string!(
    /// An exact UTF-8 vault-relative path with slash separators.
    /// Equality and ordering compare the original bytes without normalization.
    WikiPath
);

impl WikiPath {
    /// Parses a wiki path without changing its spelling.
    pub fn parse(raw: &str) -> Result<Self, CoreError> {
        if raw.starts_with('/')
            || matches!(raw.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
        {
            return Err(CoreError::invalid("path", "must be relative to the vault"));
        }
        if raw.contains(['\\', '\0']) {
            return Err(CoreError::invalid(
                "path",
                "must not contain backslashes or NUL",
            ));
        }
        if raw
            .split('/')
            .any(|component| matches!(component, "" | "." | ".."))
        {
            return Err(CoreError::invalid(
                "path",
                "must not contain empty, . or .. components",
            ));
        }
        Ok(Self(raw.to_owned()))
    }
}

/// Current page metadata, also used for keyed write replay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiPageHead {
    /// Stable page ID.
    pub id: WikiPageId,
    /// Exact path within the page's board vault.
    pub path: WikiPath,
    /// Current revision, starting at one.
    pub revision: u64,
}

/// Current content returned by an authorized read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WikiPage {
    /// Page metadata at the read snapshot.
    #[serde(flatten)]
    pub head: WikiPageHead,
    /// Exact Markdown at the current revision.
    pub markdown: String,
}

/// Validated caps for wiki page content, revision retention, vault size and import size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawWikiLimits")]
pub struct WikiLimits {
    #[serde(rename = "max_page_bytes")]
    page_bytes: u64,
    #[serde(rename = "max_prior_revisions")]
    prior_revisions: u32,
    #[serde(rename = "max_vault_bytes")]
    vault_bytes: u64,
    #[serde(rename = "max_import_pages")]
    import_pages: u32,
}

impl WikiLimits {
    /// Validates the four caps. Each must be positive and the vault cap must cover one full page.
    pub fn new(
        max_page_bytes: u64,
        max_prior_revisions: u32,
        max_vault_bytes: u64,
        max_import_pages: u32,
    ) -> Result<Self, CoreError> {
        validate_cap(
            "max_page_bytes",
            max_page_bytes,
            limits::MAX_WIKI_PAGE_BYTES,
        )?;
        validate_cap(
            "max_prior_revisions",
            u64::from(max_prior_revisions),
            u64::from(limits::MAX_WIKI_PRIOR_REVISIONS),
        )?;
        validate_cap(
            "max_vault_bytes",
            max_vault_bytes,
            limits::MAX_WIKI_VAULT_BYTES,
        )?;
        validate_cap(
            "max_import_pages",
            u64::from(max_import_pages),
            u64::from(limits::MAX_WIKI_IMPORT_PAGES),
        )?;
        if max_vault_bytes < max_page_bytes {
            return Err(CoreError::invalid(
                "max_vault_bytes",
                "must be at least max_page_bytes",
            ));
        }
        Ok(Self {
            page_bytes: max_page_bytes,
            prior_revisions: max_prior_revisions,
            vault_bytes: max_vault_bytes,
            import_pages: max_import_pages,
        })
    }

    /// Markdown byte cap for one page.
    pub fn max_page_bytes(&self) -> u64 {
        self.page_bytes
    }

    /// Prior revisions retained per page, excluding the current revision.
    pub fn max_prior_revisions(&self) -> u32 {
        self.prior_revisions
    }

    /// Combined byte cap for current and retained Markdown in one vault.
    pub fn max_vault_bytes(&self) -> u64 {
        self.vault_bytes
    }

    /// Page count cap for one import.
    pub fn max_import_pages(&self) -> u32 {
        self.import_pages
    }
}

impl Default for WikiLimits {
    fn default() -> Self {
        Self {
            page_bytes: limits::DEFAULT_WIKI_PAGE_BYTES,
            prior_revisions: limits::DEFAULT_WIKI_PRIOR_REVISIONS,
            vault_bytes: limits::DEFAULT_WIKI_VAULT_BYTES,
            import_pages: limits::DEFAULT_WIKI_IMPORT_PAGES,
        }
    }
}

#[derive(Deserialize)]
struct RawWikiLimits {
    #[serde(rename = "max_page_bytes")]
    page_bytes: u64,
    #[serde(rename = "max_prior_revisions")]
    prior_revisions: u32,
    #[serde(rename = "max_vault_bytes")]
    vault_bytes: u64,
    #[serde(rename = "max_import_pages")]
    import_pages: u32,
}

impl TryFrom<RawWikiLimits> for WikiLimits {
    type Error = CoreError;

    fn try_from(raw: RawWikiLimits) -> Result<Self, Self::Error> {
        Self::new(
            raw.page_bytes,
            raw.prior_revisions,
            raw.vault_bytes,
            raw.import_pages,
        )
    }
}

fn validate_cap(field: &'static str, value: u64, max: u64) -> Result<(), CoreError> {
    if !(1..=max).contains(&value) {
        return Err(CoreError::invalid(
            field,
            format!("must be between 1 and {max}"),
        ));
    }
    Ok(())
}
