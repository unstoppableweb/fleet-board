//! Local credential discovery and durable, private credential replacement.

use std::fmt;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use board_client::Credential;
use board_core::AgentName;

#[derive(Debug)]
pub(crate) struct MissingIdentity;

impl fmt::Display for MissingIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not registered or authenticated; run `board agent register <name>` then `export BOARD_AGENT=<name>`")
    }
}

impl std::error::Error for MissingIdentity {}

#[derive(Debug)]
pub(crate) struct TokenFileDisabled;

impl fmt::Display for TokenFileDisabled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("token files disabled in this session; set BOARD_AGENT_TOKEN")
    }
}

impl std::error::Error for TokenFileDisabled {}

#[derive(Debug)]
pub(crate) struct IdentityMismatch {
    selected: AgentName,
    actual: AgentName,
    from_token_env: bool,
}

impl fmt::Display for IdentityMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.from_token_env {
            write!(
                f,
                "selected identity @{} does not match BOARD_AGENT_TOKEN (@{})",
                self.selected, self.actual
            )
        } else {
            write!(
                f,
                "selected identity @{} does not match credential (@{})",
                self.selected, self.actual
            )
        }
    }
}

impl std::error::Error for IdentityMismatch {}

pub(crate) fn require_token_env() -> bool {
    std::env::var_os("BOARD_REQUIRE_TOKEN_ENV").is_some_and(|value| value == "1")
}

pub(crate) fn env_client_session() -> Option<String> {
    std::env::var("FLEET_SESSION_ID")
        .ok()
        .and_then(|raw| board_core::parse_client_session(&raw))
}

pub(crate) fn verify_selected_identity(
    client: &board_client::Client,
    selected: Option<&AgentName>,
) -> Result<()> {
    let Some(selected) = selected else {
        return Ok(());
    };
    let Some(actual) = client.welcome().agent.as_ref() else {
        return Ok(());
    };
    if &actual.name != selected {
        return Err(IdentityMismatch {
            selected: selected.clone(),
            actual: actual.name.clone(),
            from_token_env: std::env::var_os("BOARD_AGENT_TOKEN").is_some(),
        }
        .into());
    }
    Ok(())
}

pub(crate) fn path(home: &Path, name: &AgentName) -> PathBuf {
    home.join("agents").join(format!("{name}.token"))
}

pub(crate) async fn exists(home: &Path, name: &AgentName) -> std::io::Result<bool> {
    if require_token_env() {
        return Ok(false);
    }
    match tokio::fs::metadata(path(home, name)).await {
        Ok(metadata) => Ok(metadata.is_file()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

pub(crate) async fn resolve(home: &Path, selected: Option<&AgentName>) -> Result<Credential> {
    if std::env::var_os("BOARD_AGENT_TOKEN").is_some() {
        let token = std::env::var("BOARD_AGENT_TOKEN").map_err(|_| {
            if require_token_env() {
                anyhow::Error::new(TokenFileDisabled)
            } else {
                anyhow::Error::new(MissingIdentity)
            }
        })?;
        if token.trim().is_empty() {
            return Err(if require_token_env() {
                TokenFileDisabled.into()
            } else {
                MissingIdentity.into()
            });
        }
        return Ok(Credential::Agent(token.trim().to_owned()));
    }
    if require_token_env() {
        return Err(TokenFileDisabled.into());
    }
    let file = if let Some(name) = selected {
        path(home, name)
    } else {
        let mut entries = match tokio::fs::read_dir(home.join("agents")).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(MissingIdentity.into());
            }
            Err(error) => return Err(error).context("read agent credentials directory"),
        };
        let mut found = None;
        while let Some(entry) = entries.next_entry().await? {
            let file = entry.path();
            if file.extension().is_some_and(|ext| ext == "token")
                && entry.file_type().await?.is_file()
                && file
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|s| AgentName::parse(s).is_ok())
            {
                if found.is_some() {
                    return Err(MissingIdentity.into());
                }
                found = Some(file);
            }
        }
        found.ok_or(MissingIdentity)?
    };
    read_token_file(&file)
        .await?
        .map(Credential::Agent)
        .ok_or_else(|| MissingIdentity.into())
}

pub(crate) async fn saved_token(home: &Path, name: &AgentName) -> Result<Option<String>> {
    if require_token_env() {
        return Ok(None);
    }
    read_token_file(&path(home, name)).await
}

async fn read_token_file(file: &Path) -> Result<Option<String>> {
    match tokio::fs::read_to_string(file).await {
        Ok(token) if !token.trim().is_empty() => Ok(Some(token.trim().to_owned())),
        Ok(_) => Ok(None),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("read agent credential file"),
    }
}

/// Resolves a credential when exactly one local identity is available.
///
/// Unlike [`resolve`], absence is not an error so callers can intentionally
/// fall back to the local administrator. Ambiguous identities remain an error
/// rather than silently selecting administrator authority.
pub(crate) async fn resolve_if_present(home: &Path) -> Result<Option<Credential>> {
    if std::env::var_os("BOARD_AGENT_TOKEN").is_some() {
        return resolve(home, None).await.map(Some);
    }
    if require_token_env() {
        return Err(TokenFileDisabled.into());
    }
    let mut entries = match tokio::fs::read_dir(home.join("agents")).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("read agent credentials directory"),
    };
    let mut found = false;
    while let Some(entry) = entries.next_entry().await? {
        let file = entry.path();
        if file.extension().is_some_and(|ext| ext == "token")
            && entry.file_type().await?.is_file()
            && file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| AgentName::parse(stem).is_ok())
        {
            if found {
                return Err(MissingIdentity.into());
            }
            found = true;
        }
    }
    if found {
        resolve(home, None).await.map(Some)
    } else {
        Ok(None)
    }
}

pub(crate) async fn save(home: &Path, name: &AgentName, token: String) -> Result<PathBuf> {
    let file = path(home, name);
    tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        let directory = file.parent().context("credential parent directory")?;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(directory)?;
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700))?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        temporary
            .as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        temporary.write_all(token.as_bytes())?;
        temporary.write_all(b"\n")?;
        temporary.as_file().sync_all()?;
        let directory = std::fs::File::open(directory)?;
        directory.lock()?;
        temporary.persist(&file).map_err(|e| e.error)?;
        directory.sync_all()?;
        Ok(file)
    })
    .await
    .context("credential writer task")?
    .context("save agent credential")
}

pub(crate) async fn remove_matching(home: &Path, name: &AgentName, token: String) -> Result<()> {
    if require_token_env() {
        return Ok(());
    }
    let file = path(home, name);
    tokio::task::spawn_blocking(move || -> Result<()> {
        let directory = file.parent().context("credential parent directory")?;
        let directory = match std::fs::File::open(directory) {
            Ok(directory) => directory,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        // Share the lock with the atomic save.
        directory.lock()?;
        match std::fs::read_to_string(&file) {
            Ok(saved) if saved.trim() == token => {
                std::fs::remove_file(&file)?;
                directory.sync_all()?;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(())
    })
    .await
    .context("credential removal task")?
    .context("remove agent credential")
}
