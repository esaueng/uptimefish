//! Size limits, sync intervals and the free-space floor.

use std::io;
use std::path::Path;
use std::time::Duration;

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// The writer's limits. The defaults are the design's; `[spool]` in the
/// server's configuration sets [`max_result_bytes`](Self::max_result_bytes)
/// and [`min_free_bytes`](Self::min_free_bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Results journaled across every pending session in the spool, in
    /// bytes. Default 2 GiB. Zero journals no results, but still counts
    /// them as dropped.
    pub max_result_bytes: u64,
    /// No results are journaled while the filesystem has less than this
    /// available. Default 5 GiB.
    pub min_free_bytes: u64,
    /// No results are journaled while the filesystem has less than this
    /// share of its size available, in percent. Default 10.
    pub min_free_percent: u8,
    /// A result segment rotates before it would exceed this. Default 64 MiB.
    pub segment_bytes: u64,
    /// [`Stats::transitions_warning`](crate::Stats::transitions_warning) is
    /// set once `transitions.jsonl` reaches this. Default 64 MiB.
    pub transitions_warn_bytes: u64,
    /// Once `transitions.jsonl` reaches this, `state` and `delivery` records
    /// are dropped; every other record is still written. Default 256 MiB.
    pub transitions_max_bytes: u64,
    /// Unsynced records and results are synced at least this often, and
    /// the free space is checked as often. Default 1 s.
    pub sync_interval: Duration,
    /// Results are synced once this much is unsynced. Default 4 MiB.
    pub result_sync_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_result_bytes: 2 * GIB,
            min_free_bytes: 5 * GIB,
            min_free_percent: 10,
            segment_bytes: 64 * MIB,
            transitions_warn_bytes: 64 * MIB,
            transitions_max_bytes: 256 * MIB,
            sync_interval: Duration::from_secs(1),
            result_sync_bytes: 4 * MIB,
        }
    }
}

impl Limits {
    /// Whether `space` is under the free-space floor.
    pub(crate) fn below_floor(&self, space: Space) -> bool {
        let percent_floor = u128::from(space.total) * u128::from(self.min_free_percent);
        space.available < self.min_free_bytes || u128::from(space.available) * 100 < percent_floor
    }
}

/// A filesystem's size and the space available to the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    /// Bytes available to an unprivileged writer.
    pub available: u64,
    /// The filesystem's size in bytes.
    pub total: u64,
}

/// Reads the free space of the filesystem holding a path. Tests fake it.
pub trait DiskSpace: Send + 'static {
    fn space(&self, path: &Path) -> io::Result<Space>;
}

/// The real filesystem, through `statvfs`.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemDisk;

impl DiskSpace for SystemDisk {
    #[cfg(unix)]
    fn space(&self, path: &Path) -> io::Result<Space> {
        let stat = rustix::fs::statvfs(path)?;
        Ok(Space {
            available: stat.f_bavail.saturating_mul(stat.f_frsize),
            total: stat.f_blocks.saturating_mul(stat.f_frsize),
        })
    }

    /// Not implemented off Unix, so results are never journaled there.
    #[cfg(not(unix))]
    fn space(&self, _path: &Path) -> io::Result<Space> {
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_is_the_byte_floor_or_the_percentage() {
        let limits = Limits::default();
        let plenty = Space {
            available: 50 * GIB,
            total: 100 * GIB,
        };
        assert!(!limits.below_floor(plenty));
        // Under 5 GiB, though 25 % free.
        assert!(limits.below_floor(Space {
            available: 5 * GIB - 1,
            total: 20 * GIB,
        }));
        // Exactly 5 GiB and exactly 10 %: not below.
        assert!(!limits.below_floor(Space {
            available: 5 * GIB,
            total: 50 * GIB,
        }));
        // Over 5 GiB, but under 10 %.
        assert!(limits.below_floor(Space {
            available: 9 * GIB,
            total: 100 * GIB,
        }));
        // No overflow at the extremes.
        assert!(!limits.below_floor(Space {
            available: u64::MAX,
            total: u64::MAX,
        }));
    }

    #[cfg(unix)]
    #[test]
    fn the_system_disk_reads_a_real_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let space = SystemDisk.space(dir.path()).unwrap();
        assert!(space.total > 0);
        assert!(space.available <= space.total);
    }
}
