use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;
use sha2::{Digest, Sha256};

use crate::{discovery::read_limited, exclusions::Policy};

pub(super) struct Refresh {
    path: PathBuf,
    dirty: bool,
    pending: bool,
}

impl Refresh {
    pub(super) fn directory(database: &Path) -> PathBuf {
        database.with_extension("refresh")
    }

    pub(super) fn open(database: &Path) -> Result<Self> {
        let directory = Self::directory(database);
        fs::create_dir_all(&directory)?;
        let mut state = Self {
            path: directory.join("state"),
            dirty: true,
            pending: false,
        };
        state.invalidate()?;
        Ok(state)
    }

    pub(super) fn invalidate(&mut self) -> Result<()> {
        self.dirty = true;
        if !self.pending {
            self.publish(b"pending")?;
            self.pending = true;
        }
        Ok(())
    }

    pub(super) fn start(&mut self) -> Result<bool> {
        if self.dirty {
            self.invalidate()?;
        }
        Ok(std::mem::take(&mut self.dirty))
    }

    pub(super) fn commit(&mut self, policy: &Policy) -> Result<()> {
        // A notification received during the scan keeps the snapshot pending.
        if !self.dirty {
            let committed = self.publish(fingerprint(policy)?.as_bytes());
            if committed.is_err() {
                self.dirty = true;
            }
            committed?;
            self.pending = false;
        }
        Ok(())
    }

    pub(super) fn has_committed_policy(database: &Path, policy: &Policy) -> Result<bool> {
        if !database.is_file() {
            return Ok(false);
        }
        match read_limited(&Self::directory(database).join("state"), 64) {
            Ok(state) => Ok(state == fingerprint(policy)?.as_bytes()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    fn publish(&self, value: &[u8]) -> Result<()> {
        // Sidecar replacement lets other sessions inspect freshness without
        // opening SQLite or creating its WAL and shared-memory files.
        let mut file =
            tempfile::NamedTempFile::new_in(self.path.parent().expect("refresh state directory"))?;
        file.write_all(value)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}

fn fingerprint(policy: &Policy) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(policy)?)))
}
