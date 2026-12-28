//! Two durable copies of a scheduler checkpoint. A write-ahead copy precedes
//! publication. The stable process lock records completed initialization,
//! independently of the sequence anchor and the two checkpoint copies.
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crosslane_core::config::UntaggedConfig;
use crosslane_store::atomic::write_bytes_atomically;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{catalog::Catalog, failover::Failover, rotation::Rotation};

const SCHEMA: u32 = 1;

#[derive(Clone, Serialize, Deserialize, Default)]
pub(super) struct Durable {
    pub rotation: Rotation,
    pub catalog: Catalog,
    pub failover: Failover,
    // Contains only scheduling parameters, rule IDs, model names and limits.
    pub last_enforced: Option<UntaggedConfig>,
    pub aliases: BTreeMap<String, String>,
    #[serde(default)]
    pub ambiguous_aliases: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub identity_conflict: std::collections::BTreeSet<String>,
    pub profiles: BTreeMap<String, String>,
    pub cooldown: BTreeMap<String, u64>,
    #[serde(default)]
    pub model_backoff: BTreeMap<String, u64>,
    #[serde(default)]
    pub region_backoff: BTreeMap<String, u64>,
    pub active_identity: BTreeMap<String, u64>,
    pub saved_ms: u64,
}

#[derive(Serialize, Deserialize)]
struct Envelope {
    schema: u32,
    sequence: u64,
    state: serde_json::Value,
    digest: String,
}

fn checksum(schema: u32, sequence: u64, state: &serde_json::Value) -> io::Result<String> {
    let bytes = serde_json::to_vec(&(schema, sequence, state))?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

// Schema 1 omitted these three values when they equalled the former
// defaults. Hydrate only after the checkpoint checksum has been verified. Fresh configuration
// has different defaults, and new snapshots always write all three values.
fn decode_checkpoint(mut state: serde_json::Value) -> serde_json::Result<Durable> {
    for path in ["/rotation/policy/rotation", "/last_enforced/rotation"] {
        if let Some(rotation) = state.pointer_mut(path).and_then(|v| v.as_object_mut()) {
            rotation.entry("prefer_continuity").or_insert(false.into());
            rotation
                .entry("allow_shift_extension")
                .or_insert(false.into());
            rotation
                .entry("max_shift_extension_minutes")
                .or_insert(30.into());
        }
    }
    serde_json::from_value(state)
}

pub(super) struct Store {
    path: PathBuf,
    journal: PathBuf,
    anchor: PathBuf,
    owner: Arc<File>,
    exclusive: bool,
    initialized: AtomicBool,
    pub(super) clock_fenced: bool,
    // Retain the gate if the OS itself cannot restore a shared lock after
    // a failed upgrade. Never leave an unprotected gap for another owner.
    upgrade_fence: Option<File>,
}

fn lock_file(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).read(true).write(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn ownership_error(error: TryLockError) -> io::Error {
    match error {
        TryLockError::WouldBlock => io::Error::new(
            io::ErrorKind::WouldBlock,
            "the Kiro scheduler requires an exclusive data directory",
        ),
        TryLockError::Error(error) => error,
    }
}

// The owner file is stable across checkpoint renames. A zero-length file is
// created by legacy readers too, so only mark it after a durable checkpoint.
fn mark_initialized(owner: &File) -> io::Result<()> {
    owner.set_len(1)?;
    owner.sync_all()
}

impl Store {
    fn history(dir: &Path, owner: &File) -> io::Result<bool> {
        Ok(owner.metadata()?.len() != 0
            || [
                "pool-rotation.json",
                "pool-rotation.wal",
                "pool-rotation.seq",
                "pool-rotation.clock",
            ]
            .iter()
            .any(|name| dir.join(name).try_exists().unwrap_or(true)))
    }

    /// Before the first checkpoint only legacy readers may share the directory.
    /// Keep the lock even if the snapshot itself cannot be recovered.
    pub fn open(dir: &Path, legacy: bool) -> io::Result<(Self, io::Result<(u64, Durable)>)> {
        fs::create_dir_all(dir)?;
        let gate = lock_file(&dir.join("pool-rotation.gate"))?;
        // Openers may race each other for ownership. Only a lock upgrade
        // must exclude all openers, including concurrent legacy readers.
        gate.try_lock_shared().map_err(ownership_error)?;
        let owner = lock_file(&dir.join("pool-rotation.lock"))?;
        // Check for history *after* taking ownership. An exiting writer
        // could publish its first checkpoint between a stat and a lock.
        let exclusive = if legacy {
            owner.try_lock_shared().map_err(ownership_error)?;
            if Self::history(dir, &owner)? {
                owner.unlock()?;
                true
            } else {
                false
            }
        } else {
            true
        };
        if exclusive {
            owner.try_lock().map_err(ownership_error)?;
        }
        drop(gate);
        let initialized = owner.metadata()?.len() != 0;
        let store = Self {
            path: dir.join("pool-rotation.json"),
            journal: dir.join("pool-rotation.wal"),
            anchor: dir.join("pool-rotation.seq"),
            owner: Arc::new(owner),
            exclusive,
            initialized: AtomicBool::new(initialized),
            clock_fenced: dir.join("pool-rotation.clock").try_exists()?,
            upgrade_fence: None,
        };
        let snapshot = if exclusive {
            store.read()
        } else {
            Ok((0, Durable::default()))
        };
        // Repair a crash between the first checkpoint and its marker, and
        // accept a valid checkpoint created before markers were introduced.
        if !initialized
            && snapshot.as_ref().is_ok_and(|(seq, _)| *seq > 0)
            && store.anchor.try_exists()?
        {
            mark_initialized(&store.owner)?;
            store.initialized.store(true, Ordering::Release);
        }
        Ok((store, snapshot))
    }

    /// A detected UTC jump must survive process restart independently of
    /// the last good schedule. Never overwrite that schedule on a bad clock.
    pub async fn fence_clock(&mut self, trusted_ms: u64, observed_ms: u64) -> io::Result<()> {
        if self.clock_fenced {
            return Ok(());
        }
        self.ensure_exclusive()?;
        let path = self.path.with_extension("clock");
        let data = format!("expected_utc_ms={trusted_ms}\nobserved_utc_ms={observed_ms}\n");
        write_bytes_atomically(&path, data.as_bytes(), Some(0o600))
            .await
            .map_err(io::Error::other)?;
        self.clock_fenced = true;
        Ok(())
    }

    pub fn exclusive(&self) -> bool {
        self.exclusive
    }

    /// Lock conversion is not atomic on every platform. Serialize upgrades
    /// with openers and restore the shared lease before releasing the gate.
    pub fn ensure_exclusive(&mut self) -> io::Result<()> {
        if self.exclusive {
            return Ok(());
        }
        let dir = self.path.parent().expect("scheduler checkpoint directory");
        if self.upgrade_fence.is_some() {
            self.owner.try_lock_shared().map_err(ownership_error)?;
            self.upgrade_fence = None;
        }
        let gate = lock_file(&dir.join("pool-rotation.gate"))?;
        gate.try_lock().map_err(ownership_error)?;
        if Self::history(dir, &self.owner)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "scheduler checkpoints appeared while running in legacy mode",
            ));
        }
        self.owner.unlock()?;
        if let Err(error) = self.owner.try_lock() {
            if let Err(restore_error) = self.owner.try_lock_shared() {
                self.upgrade_fence = Some(gate);
                return Err(ownership_error(restore_error));
            }
            return Err(ownership_error(error));
        }
        self.exclusive = true;
        Ok(())
    }

    fn read(&self) -> io::Result<(u64, Durable)> {
        let sequence = match fs::read_to_string(&self.anchor) {
            Ok(s) => Some(s.trim().parse::<u64>().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid scheduler checkpoint sequence",
                )
            })?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.initialized.load(Ordering::Acquire) {
                    // An older valid snapshot alone cannot establish that a
                    // previously committed handoff or rest was preserved.
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "missing scheduler checkpoint sequence",
                    ));
                }
                None
            }
            Err(error) => return Err(error),
        };
        let mut present = false;
        let mut best = None;
        for path in [&self.path, &self.journal] {
            let bytes = match fs::read(path) {
                Ok(v) => v,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            present = true;
            let Ok(env) = serde_json::from_slice::<Envelope>(&bytes) else {
                continue;
            };
            if env.schema != SCHEMA || env.digest != checksum(env.schema, env.sequence, &env.state)?
            {
                continue;
            }
            if env.sequence < sequence.unwrap_or_default() {
                continue;
            }
            if let Ok(state) = decode_checkpoint(env.state) {
                if best.as_ref().is_none_or(|(n, _)| env.sequence > *n) {
                    best = Some((env.sequence, state));
                }
            }
        }
        if !present && sequence.is_none() {
            return Ok((0, Durable::default()));
        }
        best.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "missing or inconsistent Kiro scheduling checkpoints",
            )
        })
    }

    pub async fn save(&self, sequence: u64, state: Durable) -> io::Result<()> {
        if !self.exclusive {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "scheduler checkpoint writes require exclusive ownership",
            ));
        }
        let serialized = tokio::task::spawn_blocking(move || -> io::Result<Vec<u8>> {
            let state = serde_json::to_value(state)?;
            let digest = checksum(SCHEMA, sequence, &state)?;
            Ok(serde_json::to_vec(&Envelope {
                schema: SCHEMA,
                sequence,
                state,
                digest,
            })?)
        })
        .await
        .map_err(io::Error::other)??;
        for (path, bytes) in [
            (&self.journal, serialized.as_slice()),
            (&self.path, serialized.as_slice()),
            (&self.anchor, sequence.to_string().as_bytes()),
        ] {
            write_bytes_atomically(path, bytes, Some(0o600))
                .await
                .map_err(io::Error::other)?;
        }
        if !self.initialized.load(Ordering::Acquire) {
            let owner = Arc::clone(&self.owner);
            tokio::task::spawn_blocking(move || mark_initialized(&owner))
                .await
                .map_err(io::Error::other)??;
            self.initialized.store(true, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omitted_checkpoint_flags_keep_the_old_policy_without_changing_new_snapshots() {
        let state = Durable {
            last_enforced: Some(UntaggedConfig::default()),
            ..Default::default()
        };
        let mut image = serde_json::to_value(&state).unwrap();
        let restored = decode_checkpoint(image.clone()).unwrap();
        assert_eq!(serde_json::to_value(restored).unwrap(), image);
        for path in ["/rotation/policy/rotation", "/last_enforced/rotation"] {
            let rotation = image.pointer_mut(path).unwrap().as_object_mut().unwrap();
            rotation.remove("prefer_continuity");
            rotation.remove("allow_shift_extension");
            rotation.remove("max_shift_extension_minutes");
        }
        let restored = serde_json::to_value(decode_checkpoint(image).unwrap()).unwrap();
        for path in ["/rotation/policy/rotation", "/last_enforced/rotation"] {
            let rotation = restored.pointer(path).unwrap();
            assert_eq!(rotation["prefer_continuity"], false);
            assert_eq!(rotation["allow_shift_extension"], false);
            assert_eq!(rotation["max_shift_extension_minutes"], 30);
        }
    }
}
