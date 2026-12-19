//! The current Nexus session for a project. Writers hold the project's start.lock.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

pub const TOKEN_ENV: &str = "MULTIVERSE_NEXUS_TOKEN";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub project_root: PathBuf,
    pub workspace_id: String,
    pub pane_id: String,
    pub agent_name: String,
    pub token: String,
    pub started_at: String,
}

pub fn path(root: &Path) -> PathBuf {
    root.join(".multiverse/nexus.claim")
}

fn error(root: &Path, detail: impl std::fmt::Display) -> io::Error {
    io::Error::other(format!("{}: {detail}", path(root).display()))
}

pub fn read(root: &Path) -> io::Result<Option<Claim>> {
    let bytes = match fs::read(path(root)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(root, e)),
    };
    let claim: Claim = serde_json::from_slice(&bytes).map_err(|e| error(root, e))?;
    if claim.project_root != fs::canonicalize(root).map_err(|e| error(root, e))?
        || [
            &claim.workspace_id,
            &claim.pane_id,
            &claim.agent_name,
            &claim.token,
        ]
        .iter()
        .any(|s| s.is_empty() || s.chars().any(char::is_control))
        || OffsetDateTime::parse(&claim.started_at, &Rfc3339).is_err()
    {
        return Err(error(root, "malformed Nexus claim"));
    }
    Ok(Some(claim))
}

impl Claim {
    pub fn fresh(root: &Path, workspace: &str, pane: &str, agent: &str) -> io::Result<Self> {
        let mut bytes = [0u8; 32];
        File::open("/dev/urandom")?.read_exact(&mut bytes)?;
        Ok(Self {
            project_root: fs::canonicalize(root)?,
            workspace_id: workspace.into(),
            pane_id: pane.into(),
            agent_name: agent.into(),
            token: bytes.iter().map(|b| format!("{b:02x}")).collect(),
            started_at: OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .map_err(io::Error::other)?,
        })
    }

    /// Atomically replace a claim at mode 0600. Caller holds start.lock.
    pub fn write(&self) -> io::Result<()> {
        let root = &self.project_root;
        fs::create_dir_all(root.join(".multiverse"))?;
        let bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        mv_core::atomic::write_atomic(&path(root), &bytes).map_err(|e| error(root, e))
    }
}

/// A missing claim permits legacy sessions, but never verifies a sender.
pub fn check(root: &Path, project: &str, token: &str) -> io::Result<()> {
    if token.is_empty() {
        return Ok(());
    }
    if let Some(claim) = read(root)? {
        if token != claim.token {
            return Err(io::Error::other(format!(
                "this session is no longer the Nexus for {project} (a newer one started at {}); stop this session",
                claim.started_at
            )));
        }
    }
    Ok(())
}

pub fn verified(root: &Path, token: Option<&str>) -> bool {
    token
        .filter(|token| !token.is_empty())
        .is_some_and(|token| read(root).ok().flatten().is_some_and(|c| c.token == token))
}

/// Remove only the captured session, under start.lock, after a successful close.
pub fn remove_if_token(root: &Path, token: &str) -> io::Result<bool> {
    if read(root)?.is_some_and(|c| c.token == token) {
        fs::remove_file(path(root)).map_err(|e| error(root, e))?;
        mv_core::atomic::fsync_dir(&root.join(".multiverse"))?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_token_is_absent_for_sender_verification() {
        let dir = tempfile::tempdir().unwrap();
        Claim::fresh(dir.path(), "w1", "w1:p1", "demo-nexus")
            .unwrap()
            .write()
            .unwrap();
        assert!(!verified(dir.path(), None));
        assert_eq!(verified(dir.path(), Some("")), verified(dir.path(), None));
        // Empty callers bypass claim reads even if the claim is damaged.
        fs::write(path(dir.path()), "broken").unwrap();
        assert!(check(dir.path(), "demo", "").is_ok());
        assert!(!verified(dir.path(), Some("")));
    }

    #[test]
    fn private_atomic_claim_roundtrip_rotation_and_conditional_removal() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        assert!(read(&root).unwrap().is_none());
        assert!(!verified(&root, Some("legacy")));
        let first = Claim::fresh(&root, "w1", "w1:p1", "demo-nexus").unwrap();
        first.write().unwrap();
        assert_eq!(read(&root).unwrap(), Some(first.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path(&root)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let second = Claim::fresh(&root, "w2", "w2:p1", "demo-nexus").unwrap();
        assert_ne!(first.token, second.token);
        second.write().unwrap();
        assert!(check(&root, "demo", &first.token).is_err());
        assert!(!remove_if_token(&root, &first.token).unwrap());
        assert!(verified(&root, Some(&second.token)));
        assert!(remove_if_token(&root, &second.token).unwrap());
        fs::write(path(&root), "broken").unwrap();
        assert!(read(&root).unwrap_err().to_string().contains("nexus.claim"));
    }
}
