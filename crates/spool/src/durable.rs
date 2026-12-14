//! Creating and syncing files and directories.
//!
//! Every sync, every cut, and the creation of and every write to a result
//! segment go through [`Fs`], so the tests can see the syncs a crash
//! depends on, in order, and fail or hold one. Outside the tests [`Fs`] is
//! empty and calls the filesystem directly.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
#[cfg(any(test, feature = "test-support"))]
use std::path::PathBuf;
#[cfg(any(test, feature = "test-support"))]
use std::sync::{Arc, Mutex, PoisonError};

/// The filesystem, as the spool and its writers use it.
#[derive(Clone, Default)]
pub(crate) struct Fs {
    #[cfg(any(test, feature = "test-support"))]
    hook: Option<Arc<Hook>>,
}

impl Fs {
    /// Watches every operation through `hook`.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn hooked(hook: Arc<Hook>) -> Self {
        Self { hook: Some(hook) }
    }

    /// Syncs a directory, so a file created or renamed in it stays after a
    /// crash.
    pub(crate) fn sync_dir(&self, path: &Path) -> io::Result<()> {
        self.run(Op::SyncDir, path, || {
            #[cfg(unix)]
            {
                File::open(path)?.sync_all()
            }
            #[cfg(not(unix))]
            {
                Ok(())
            }
        })
    }

    /// `sync_data` on a file.
    pub(crate) fn sync_data(&self, file: &File, path: &Path) -> io::Result<()> {
        self.run(Op::SyncFile, path, || file.sync_data())
    }

    /// `sync_all` on a file.
    pub(crate) fn sync_all(&self, file: &File, path: &Path) -> io::Result<()> {
        self.run(Op::SyncFile, path, || file.sync_all())
    }

    /// Creates a file that must not exist yet. The caller syncs its
    /// directory.
    pub(crate) fn create_new(&self, path: &Path) -> io::Result<File> {
        self.run(Op::Create, path, || File::create_new(path))
    }

    /// Cuts a file to `len` bytes. The caller syncs it.
    pub(crate) fn set_len(&self, file: &File, path: &Path, len: u64) -> io::Result<()> {
        self.run(Op::SetLen, path, || file.set_len(len))
    }

    /// Writes to a file, as [`Write::write`] does.
    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn write(&self, mut file: &File, _: &Path, buf: &[u8]) -> io::Result<usize> {
        file.write(buf)
    }

    /// Writes to a file, as [`Write::write`] does. A write the hook fails
    /// still writes the first half of `buf`, as a disk that fills up
    /// mid-write does, so it can leave a torn line.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn write(&self, mut file: &File, path: &Path, buf: &[u8]) -> io::Result<usize> {
        let Some(hook) = &self.hook else {
            return file.write(buf);
        };
        if let Err(e) = (hook.before)(Op::Write, path) {
            file.write_all(&buf[..buf.len() / 2])?;
            return Err(e);
        }
        let written = file.write(buf)?;
        hook.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((Op::Write, path.to_owned()));
        Ok(written)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn run<T>(&self, op: Op, path: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let Some(hook) = &self.hook else {
            return f();
        };
        (hook.before)(op, path)?;
        let value = f()?;
        hook.log
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((op, path.to_owned()));
        Ok(value)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn run<T>(&self, _: Op, _: &Path, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        f()
    }
}

/// Creates a directory, mode 0750, without syncing; one that exists
/// already is fine. Never creates a missing parent: that would be an entry
/// no caller knows to sync, so a missing parent fails with `NotFound`.
pub(crate) fn create_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o750);
    match builder.create(path) {
        Err(e)
            if e.kind() == io::ErrorKind::AlreadyExists
                && fs::metadata(path).is_ok_and(|meta| meta.is_dir()) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// An operation [`Fs`] does.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Op {
    SyncDir,
    SyncFile,
    Create,
    SetLen,
    Write,
}

/// Runs before each operation. An error fails the operation; blocking
/// holds it.
#[cfg(any(test, feature = "test-support"))]
type Before = Box<dyn Fn(Op, &Path) -> io::Result<()> + Send + Sync>;

/// Sees every operation before it runs, and logs it once it has succeeded.
#[cfg(any(test, feature = "test-support"))]
pub(crate) struct Hook {
    pub before: Before,
    pub log: Mutex<Vec<(Op, PathBuf)>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Hook {
    /// Logs every operation and fails none.
    #[cfg(test)]
    pub(crate) fn recorder() -> Arc<Self> {
        Self::with(|_, _| Ok(()))
    }

    pub(crate) fn with(
        before: impl Fn(Op, &Path) -> io::Result<()> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            before: Box::new(before),
            log: Mutex::new(Vec::new()),
        })
    }

    /// The operations so far, emptying the log.
    #[cfg(test)]
    pub(crate) fn take(&self) -> Vec<(Op, PathBuf)> {
        std::mem::take(&mut *self.log.lock().unwrap_or_else(PoisonError::into_inner))
    }
}
