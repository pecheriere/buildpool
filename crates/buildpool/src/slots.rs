use crate::Worker;
use anyhow::{Context, Result};
use std::{
    fs::{File, OpenOptions, TryLockError},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

pub struct Slot {
    pub worker: Worker,
    pub number: u16,
    _lock: File,
    _gate: File,
    activity: PathBuf,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let _ = touch(&self.activity);
    }
}

pub(crate) struct Slots {
    directory: PathBuf,
}

impl Slots {
    pub(crate) fn open(directory: &Path) -> Result<Self> {
        std::fs::create_dir_all(directory)
            .with_context(|| format!("creating slot state directory {}", directory.display()))?;
        Ok(Self {
            directory: directory.canonicalize()?,
        })
    }

    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn exclusive(&self, name: &str) -> Result<Option<File>> {
        lock(&self.directory.join(format!("{name}.gate")), false)
    }

    pub(crate) fn is_draining(&self, name: &str) -> bool {
        self.directory.join(format!("{name}.draining")).is_file()
    }

    pub(crate) fn mark_draining(&self, name: &str) -> Result<()> {
        touch(&self.directory.join(format!("{name}.draining")))
    }

    pub(crate) fn is_retiring(&self, name: &str) -> bool {
        self.directory.join(format!("{name}.retiring")).is_file()
    }

    pub(crate) fn mark_retiring(&self, name: &str) -> Result<()> {
        self.mark_draining(name)?;
        touch(&self.directory.join(format!("{name}.retiring")))
    }

    pub(crate) fn clear_draining(&self, name: &str) -> Result<()> {
        for suffix in ["retiring", "draining"] {
            match std::fs::remove_file(self.directory.join(format!("{name}.{suffix}"))) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }

    pub(crate) fn reset_idle(&self, name: &str) -> Result<()> {
        touch(&self.directory.join(format!("{name}.activity")))
    }

    pub(crate) fn idle_for(&self, name: &str) -> Result<Duration> {
        let activity = self.directory.join(format!("{name}.activity"));
        let file = open(&activity)?;
        Ok(file.metadata()?.modified()?.elapsed().unwrap_or_default())
    }

    pub(crate) fn occupied(&self, worker: &Worker) -> Result<u32> {
        let mut busy = 0;
        for number in 1..=worker.slots.get() {
            if lock(&self.slot_path(worker, number), false)?.is_none() {
                busy += 1;
            }
        }
        Ok(busy)
    }

    pub(crate) fn try_acquire(&self, worker: &Worker) -> Result<Option<Slot>> {
        let Some(gate) = lock(&self.directory.join(format!("{}.gate", worker.name)), true)? else {
            return Ok(None);
        };
        if self.is_draining(&worker.name) {
            return Ok(None);
        }
        for number in 1..=worker.slots.get() {
            if let Some(file) = lock(&self.slot_path(worker, number), false)? {
                let activity = self.directory.join(format!("{}.activity", worker.name));
                touch(&activity)?;
                return Ok(Some(Slot {
                    worker: worker.clone(),
                    number,
                    _lock: file,
                    _gate: gate,
                    activity,
                }));
            }
        }
        Ok(None)
    }

    fn slot_path(&self, worker: &Worker, number: u16) -> PathBuf {
        self.directory
            .join(format!("{}-{number}.lock", worker.name))
    }
}

pub(crate) fn open(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

pub(crate) fn lock(path: &Path, shared: bool) -> Result<Option<File>> {
    let file = open(path)?;
    match if shared {
        file.try_lock_shared()
    } else {
        file.try_lock()
    } {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("locking {}", path.display()))
        }
    }
}

fn touch(path: &Path) -> Result<()> {
    open(path)?.set_modified(SystemTime::now())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Provider;

    #[test]
    fn independent_pool_handles_cannot_claim_the_same_slot() {
        let directory = tempfile::tempdir().unwrap();
        let first_pool = Slots::open(directory.path()).unwrap();
        let second_pool = Slots::open(directory.path()).unwrap();
        let worker = Worker {
            name: "aws-1".into(),
            provider: Provider::Aws,
            platform: "linux/amd64".into(),
            slots: 2.try_into().unwrap(),
            engine: Some("tcp://127.0.0.1:1234".into()),
        };
        let first = first_pool.try_acquire(&worker).unwrap().unwrap();
        let second = second_pool.try_acquire(&worker).unwrap().unwrap();
        assert_eq!(first.number, 1);
        assert_eq!(second.number, 2);
        assert!(first_pool.try_acquire(&worker).unwrap().is_none());
        assert!(first_pool.exclusive(&worker.name).unwrap().is_none());
        drop(first);
        assert_eq!(second_pool.try_acquire(&worker).unwrap().unwrap().number, 1);
        drop(second);
        let gate = first_pool.exclusive(&worker.name).unwrap().unwrap();
        first_pool.mark_retiring(&worker.name).unwrap();
        drop(gate);
        assert!(second_pool.try_acquire(&worker).unwrap().is_none());
        first_pool.clear_draining(&worker.name).unwrap();
        assert!(second_pool.try_acquire(&worker).unwrap().is_some());
    }
}
