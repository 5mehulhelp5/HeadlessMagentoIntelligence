use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use anyhow::Result;

use crate::discovery::read_limited;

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

    pub(super) fn commit(&mut self, fingerprint: &str) -> Result<()> {
        // A notification received during the scan keeps the snapshot pending.
        if !self.dirty {
            let committed = self.publish(fingerprint.as_bytes());
            if committed.is_err() {
                self.dirty = true;
            }
            committed?;
            self.pending = false;
        }
        Ok(())
    }

    pub(super) fn has_committed_scope(database: &Path, fingerprint: &str) -> Result<bool> {
        if !database.is_file() {
            return Ok(false);
        }
        match read_limited(&Self::directory(database).join("state"), 64) {
            Ok(state) => Ok(state == fingerprint.as_bytes()),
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
