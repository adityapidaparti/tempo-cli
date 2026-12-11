//! Local and remote telemetry adapters.
//!
//! All local SQLite stores are opened strictly read-only and never write WAL/SHM
//! sidecars next to Apple/browser databases.

pub mod biome;
pub mod browser;
pub mod knowledge_c;
pub mod nextdns;
pub mod rescuetime;

use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::fs;
use std::path::{Path, PathBuf};

/// A read-only SQLite connection plus an optional temp-file copy cleaned up on drop.
pub struct ReadOnlySqlite {
    pub conn: Connection,
    temp_files: Vec<PathBuf>,
}

impl Drop for ReadOnlySqlite {
    fn drop(&mut self) {
        for p in &self.temp_files {
            let _ = fs::remove_file(p);
        }
    }
}

/// Open a SQLite database strictly read-only without ever writing WAL/SHM files next to the original.
///
/// Strategy:
/// 1. If `copy_first` is true (needed for live Chromium/Brave databases) OR if a non-empty `-wal`
///    sidecar exists (e.g. live `knowledgeC.db` with uncheckpointed writes), copy the DB and any
///    `-wal`/`-shm` sidecars into a private temp location and open that copy read-only so we read
///    the freshest events while never mutating the original directory.
/// 2. Otherwise open directly via `file:<path>?mode=ro&immutable=1`, falling back to temp copy on lock.
pub fn open_sqlite_readonly(path: &Path, copy_first: bool) -> Result<ReadOnlySqlite> {
    if !path.exists() {
        anyhow::bail!("database not found at {}", path.display());
    }
    let wal_path = sidecar_path(path, "-wal");
    let has_active_wal = fs::metadata(&wal_path).map(|m| m.len() > 0).unwrap_or(false);
    if copy_first || has_active_wal {
        return open_via_temp_copy(path, has_active_wal);
    }
    let uri = sqlite_ro_immutable_uri(path);
    match Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI) {
        Ok(conn) => {
            if conn.prepare("SELECT 1").is_ok() {
                return Ok(ReadOnlySqlite { conn, temp_files: Vec::new() });
            }
            open_via_temp_copy(path, false)
        }
        Err(_) => open_via_temp_copy(path, false),
    }
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut s = base.as_os_str().to_os_string();
    s.push(suffix);
    PathBuf::from(s)
}

fn open_via_temp_copy(path: &Path, include_wal: bool) -> Result<ReadOnlySqlite> {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = std::env::temp_dir().join(format!(
        "tempo-ro-{}-{}-{n}.sqlite",
        std::process::id(),
        path.file_name().and_then(|s| s.to_str()).unwrap_or("db")
    ));
    fs::copy(path, &tmp_path).with_context(|| {
        format!(
            "cannot read {} (grant Full Disk Access to your terminal if this is a protected macOS store)",
            path.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600));
    }
    let mut temp_files = vec![tmp_path.clone()];

    if include_wal {
        let wal_src = sidecar_path(path, "-wal");
        let shm_src = sidecar_path(path, "-shm");
        let wal_dst = sidecar_path(&tmp_path, "-wal");
        let shm_dst = sidecar_path(&tmp_path, "-shm");
        if wal_src.exists() && fs::copy(&wal_src, &wal_dst).is_ok() {
            temp_files.push(wal_dst);
            if shm_src.exists() && fs::copy(&shm_src, &shm_dst).is_ok() {
                temp_files.push(shm_dst.clone());
            } else {
                // SQLite may create a -shm file in temp_dir when opening WAL read-only; clean it up on drop.
                temp_files.push(shm_dst);
            }
            // Open without `immutable=1` on the private temp copy so SQLite reads the copied `-wal` frames.
            let raw = tmp_path.to_string_lossy();
            let escaped = raw.replace('%', "%25").replace('?', "%3F").replace('#', "%23");
            let uri = format!("file:{escaped}?mode=ro");
            if let Ok(conn) = Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI) {
                if conn.prepare("SELECT 1").is_ok() {
                    return Ok(ReadOnlySqlite { conn, temp_files });
                }
            }
        }
    }

    let uri = sqlite_ro_immutable_uri(&tmp_path);
    let conn = Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)
        .with_context(|| format!("opening temp copy of {}", path.display()))?;
    Ok(ReadOnlySqlite { conn, temp_files })
}

fn sqlite_ro_immutable_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    // Minimal percent-encoding for SQLite URI reserved chars (`?`, `#`, `%`).
    let escaped = raw.replace('%', "%25").replace('?', "%3F").replace('#', "%23");
    format!("file:{escaped}?mode=ro&immutable=1")
}
