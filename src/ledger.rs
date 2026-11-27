// SPDX-License-Identifier: Apache-2.0

//! What `pouletb serve` remembers about each torrent between runs, beside
//! librqbit's own session file: the seed limits a client set, and the totals
//! librqbit starts again from zero on every run (bytes uploaded, seconds
//! downloading and seeding). Stored as JSON keyed by info hash.

use std::{
    collections::BTreeMap,
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::Context;
use librqbit::dht::Id20;
use serde::{Deserialize, Serialize};

use crate::rpc::SeedLimits;

#[derive(Serialize, Deserialize, Clone, Copy, Default, PartialEq, Debug)]
#[serde(default, deny_unknown_fields)]
pub struct Entry {
    pub limits: SeedLimits,
    pub uploaded_ever: u64,
    pub seconds_downloading: u64,
    pub seconds_seeding: u64,
}

pub struct Ledger {
    path: PathBuf,
    entries: BTreeMap<String, Entry>,
    dirty: bool,
}

impl Ledger {
    /// A missing file is an empty ledger; a malformed one is an error naming it.
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let entries = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("invalid ledger {}", path.display()))?,
            Err(e) if e.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
        };
        Ok(Self {
            path: path.to_path_buf(),
            entries,
            dirty: false,
        })
    }

    pub fn get(&self, hash: &Id20) -> Entry {
        self.entries
            .get(&hash.as_string())
            .copied()
            .unwrap_or_default()
    }

    pub fn update(&mut self, hash: &Id20, change: impl FnOnce(&mut Entry)) {
        let key = hash.as_string();
        let created = !self.entries.contains_key(&key);
        let entry = self.entries.entry(key).or_default();
        let before = *entry;
        change(entry);
        self.dirty |= created || *entry != before;
    }

    pub fn remove(&mut self, hash: &Id20) {
        self.dirty |= self.entries.remove(&hash.as_string()).is_some();
    }

    /// Write the ledger if it changed, through a temporary file so a crash
    /// mid-write never leaves it truncated.
    pub fn save_if_dirty(&mut self) -> anyhow::Result<()> {
        if !self.dirty {
            return Ok(());
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(&self.entries)?)
            .with_context(|| format!("cannot write {}", tmp.display()))?;
        fs::rename(&tmp, &self.path)
            .with_context(|| format!("cannot replace {}", self.path.display()))?;
        self.dirty = false;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{env, process, str::FromStr};

    use super::*;
    use crate::rpc::LimitMode;

    #[test]
    fn round_trips_through_the_file() {
        let dir = env::temp_dir().join(format!("pouletb-ledger-{}", process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ledger.json");
        let hash = Id20::from_str("c9e15763f722f23e98a29decdfae341b98d53056").unwrap();

        let mut ledger = Ledger::load(&path).unwrap();
        assert_eq!(ledger.get(&hash), Entry::default());
        ledger.update(&hash, |e| {
            e.uploaded_ever = 42;
            e.limits.ratio_mode = LimitMode::Single;
        });
        ledger.save_if_dirty().unwrap();

        let reloaded = Ledger::load(&path).unwrap();
        assert_eq!(reloaded.get(&hash).uploaded_ever, 42);
        assert_eq!(reloaded.get(&hash).limits.ratio_mode, LimitMode::Single);

        fs::write(&path, "garbage").unwrap();
        let err = Ledger::load(&path).err().unwrap().to_string();
        assert!(err.contains("invalid ledger"), "{err}");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unchanged_updates_do_not_dirty() {
        let mut ledger = Ledger::load(Path::new("/nonexistent/ledger.json")).unwrap();
        let hash = Id20::default();
        ledger.update(&hash, |_| {});
        assert!(ledger.dirty, "a new entry is a change");
        ledger.dirty = false;
        ledger.update(&hash, |_| {});
        assert!(!ledger.dirty);
    }
}
