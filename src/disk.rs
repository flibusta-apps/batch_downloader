use std::{
    io::{self, Seek, SeekFrom, Write},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Mutex,
    },
};

use crate::config::CONFIG;

static USED: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy)]
pub(crate) enum QuotaError {
    Book(u64),
    Books(usize),
    Archive(u64),
    Disk(u64),
}

impl std::fmt::Display for QuotaError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Book(max) => write!(f, "Book exceeds maximum size ({max} bytes)"),
            Self::Books(max) => write!(f, "Task exceeds maximum book count ({max})"),
            Self::Archive(max) => write!(f, "Archive exceeds maximum size ({max} bytes)"),
            Self::Disk(max) => write!(f, "Disk budget exhausted ({max} bytes)"),
        }
    }
}

impl std::error::Error for QuotaError {}

pub(crate) fn quota_error(err: &(dyn std::error::Error + 'static)) -> Option<QuotaError> {
    if let Some(quota) = err.downcast_ref::<QuotaError>() {
        Some(*quota)
    } else if let Some(err) = err.downcast_ref::<io::Error>() {
        err.get_ref().and_then(|inner| quota_error(inner))
    } else {
        err.source().and_then(quota_error)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Lease(u64);

impl Lease {
    pub(crate) fn grow(&mut self, amount: u64) -> Result<(), QuotaError> {
        let max = CONFIG.disk_budget_bytes;
        let mut used = USED.load(Relaxed);
        loop {
            let next = used
                .checked_add(amount)
                .filter(|&next| next <= max)
                .ok_or(QuotaError::Disk(max))?;
            match USED.compare_exchange_weak(used, next, Relaxed, Relaxed) {
                Ok(_) => break,
                Err(actual) => used = actual,
            }
        }
        self.0 += amount;
        Ok(())
    }

    fn shrink_to(&mut self, size: u64) {
        USED.fetch_sub(self.0 - size, Relaxed);
        self.0 = size;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.shrink_to(0);
    }
}

#[derive(Debug)]
pub(crate) struct TempBook {
    pub(crate) file: std::fs::File,
    pub(crate) lease: Lease,
}

/// The writer and result (including open HTTP responses) hold this artifact.
/// Keep its disk charge until the bytes are no longer accessible.
#[derive(Debug)]
pub(crate) struct ArchiveArtifact {
    pub(crate) partial: PathBuf,
    pub(crate) result: PathBuf,
    lease: Mutex<Lease>,
}

impl ArchiveArtifact {
    pub(crate) fn new(partial: PathBuf, result: PathBuf) -> Self {
        Self {
            partial,
            result,
            lease: Mutex::default(),
        }
    }

    pub(crate) fn reserve(&self, bytes: u64) -> Result<(), QuotaError> {
        self.lease.lock().unwrap().grow(bytes)
    }

    pub(crate) fn shrink_to(&self, bytes: u64) {
        self.lease.lock().unwrap().shrink_to(bytes);
    }
}

impl Drop for ArchiveArtifact {
    fn drop(&mut self) {
        for path in [&self.partial, &self.result] {
            if let Err(err) = std::fs::remove_file(path) {
                if err.kind() != io::ErrorKind::NotFound {
                    tracing::warn!(path = %path.display(), %err, "could not remove archive; keeping its quota charged until restart");
                    std::mem::forget(std::mem::take(self.lease.get_mut().unwrap()));
                }
            }
        }
    }
}

/// The ZIP writer seeks backwards to patch headers, so cap the highest
/// written offset (including central directory), not cumulative writes.
pub(crate) struct LimitedWriter<W> {
    pub(crate) inner: W,
    pub(crate) max: u64,
    pub(crate) high_water: u64,
    pub(crate) artifact: std::sync::Arc<ArchiveArtifact>,
}

impl<W: Write + Seek> Write for LimitedWriter<W> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let pos = self.inner.stream_position()?;
        if data.len() as u64 > self.max.saturating_sub(pos) {
            return Err(io::Error::other(QuotaError::Archive(self.max)));
        }
        let end = pos + data.len() as u64;
        if end > self.high_water {
            self.artifact
                .reserve(end - self.high_water)
                .map_err(io::Error::other)?;
            self.high_water = end;
        }
        self.inner.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for LimitedWriter<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        self.inner.stream_position()
    }
}
