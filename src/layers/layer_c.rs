use rustc_hash::FxHashMap;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, FileExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_STAGE_INSTANCE: AtomicU64 = AtomicU64::new(1);

/// Layer C: NVMe Staging Block Cache
///
/// Writes newly created blocks/chunks to a flat append-only staging file via
/// `pwrite()`/`pread()` without per-write `fsync()`, letting the OS page cache
/// batch flushes while avoiding unbounded heap usage.
pub struct LayerC {
    /// Maps cache_id to block metadata (offset and length in staging file)
    pub blocks: FxHashMap<u64, CacheBlockMeta>,
    next_id: AtomicU64,
    stage_file: Option<File>,
    stage_dir: PathBuf,
    write_cursor: u64,
    persistent: bool,
}

#[derive(Debug, Clone)]
pub struct CacheBlockMeta {
    pub ref_count: u64,
    pub file_offset: u64,
    pub length: u64,
}

fn default_staging_dir() -> PathBuf {
    let pid = std::process::id();
    let instance_id = NEXT_STAGE_INSTANCE.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("mantle")
        .join(format!("stage_{}_{}_{}", pid, instance_id, nanos))
}

impl LayerC {
    pub fn new() -> io::Result<Self> {
        Self::with_staging_dir(default_staging_dir())
    }

    pub fn with_staging_dir(stage_dir: PathBuf) -> io::Result<Self> {
        Self::open_staging_dir(stage_dir, false)
    }

    pub fn with_persistent_dir(stage_dir: PathBuf) -> io::Result<Self> {
        Self::open_staging_dir(stage_dir, true)
    }

    fn open_staging_dir(stage_dir: PathBuf, persistent: bool) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&stage_dir)?;
        std::fs::set_permissions(&stage_dir, Permissions::from_mode(0o700))?;

        let stage_path = stage_dir.join("stage.bin");
        let stage_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(!persistent)
            .mode(0o600)
            .open(&stage_path)?;
        std::fs::set_permissions(&stage_path, Permissions::from_mode(0o600))?;

        log::info!("LayerC: NVMe staging file at {:?}", stage_path);

        Ok(Self {
            blocks: FxHashMap::default(),
            next_id: AtomicU64::new(1),
            stage_file: Some(stage_file),
            stage_dir,
            write_cursor: 0,
            persistent,
        })
    }

    pub fn restore_block(&mut self, id: u64, meta: CacheBlockMeta) {
        self.blocks.insert(id, meta);
    }

    pub fn restore_cursors(&mut self, next_id: u64, write_cursor: u64) {
        self.next_id.store(next_id.max(1), Ordering::SeqCst);
        self.write_cursor = write_cursor;
    }

    pub fn sync(&self) -> io::Result<()> {
        if let Some(ref stage_file) = self.stage_file {
            stage_file.sync_all()?;
        }
        Ok(())
    }

    pub fn write_block(&mut self, data: &[u8]) -> io::Result<u64> {
        let stage_file = self.stage_file.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Other, "LayerC staging file is closed")
        })?;

        let offset = self.write_cursor;
        let length = data.len() as u64;
        let next_cursor = offset.checked_add(length).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "LayerC staging file offset overflow")
        })?;

        stage_file.write_all_at(data, offset)?;

        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        self.write_cursor = next_cursor;
        self.blocks.insert(
            id,
            CacheBlockMeta {
                ref_count: 1,
                file_offset: offset,
                length,
            },
        );
        Ok(id)
    }

    pub fn read_block(&self, cache_id: u64, offset: u64, length: usize) -> io::Result<Option<Vec<u8>>> {
        let Some(meta) = self.blocks.get(&cache_id) else {
            return Ok(None);
        };
        if offset > meta.length {
            return Ok(None);
        }

        let max_len = (meta.length - offset) as usize;
        let read_len = length.min(max_len);

        if read_len == 0 {
            return Ok(Some(vec![]));
        }

        let read_offset = meta.file_offset.checked_add(offset).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "LayerC read offset overflow")
        })?;

        let stage_file = self.stage_file.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::Other, "LayerC staging file is closed")
        })?;
        let mut buf = vec![0u8; read_len];
        stage_file.read_exact_at(&mut buf, read_offset)?;
        Ok(Some(buf))
    }

    pub fn increment_ref(&mut self, cache_id: u64) {
        if let Some(meta) = self.blocks.get_mut(&cache_id) {
            meta.ref_count += 1;
        }
    }

    pub fn decrement_ref(&mut self, cache_id: u64) {
        let mut remove = false;
        if let Some(meta) = self.blocks.get_mut(&cache_id) {
            if meta.ref_count > 0 {
                meta.ref_count -= 1;
            }
            if meta.ref_count == 0 {
                remove = true;
            }
        }
        if remove {
            self.blocks.remove(&cache_id);
        }
    }

    /// Clears all block metadata and truncates the staging file to reclaim disk space.
    pub fn clear(&mut self) {
        self.blocks.clear();
        self.write_cursor = 0;
        if let Some(ref stage_file) = self.stage_file {
            if let Err(e) = stage_file.set_len(0) {
                log::error!("LayerC: failed to truncate staging file on clear: {}", e);
            }
        }
    }
}

impl Drop for LayerC {
    fn drop(&mut self) {
        // Close the file descriptor before removing ephemeral staging directories.
        self.stage_file.take();
        if self.persistent {
            return;
        }
        if let Err(e) = std::fs::remove_dir_all(&self.stage_dir) {
            if e.kind() != io::ErrorKind::NotFound {
                log::warn!(
                    "LayerC: failed to remove staging dir {:?}: {}",
                    self.stage_dir,
                    e
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_stage_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mantle_test_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn test_write_and_partial_reads() {
        let dir = temp_stage_dir("write_read");
        let mut layer = LayerC::with_staging_dir(dir).unwrap();

        let id1 = layer.write_block(b"hello world").unwrap();
        let id2 = layer.write_block(b"abcdef").unwrap();

        assert_eq!(layer.read_block(id1, 0, 11).unwrap().as_deref(), Some(b"hello world".as_slice()));
        assert_eq!(layer.read_block(id1, 6, 5).unwrap().as_deref(), Some(b"world".as_slice()));
        assert_eq!(layer.read_block(id1, 6, 100).unwrap().as_deref(), Some(b"world".as_slice()));
        assert_eq!(layer.read_block(id1, 11, 5).unwrap().as_deref(), Some(b"".as_slice()));
        assert_eq!(layer.read_block(id1, 12, 5).unwrap(), None);
        assert_eq!(layer.read_block(id2, 2, 3).unwrap().as_deref(), Some(b"cde".as_slice()));
        assert_eq!(layer.read_block(9999, 0, 4).unwrap(), None);
    }

    #[test]
    fn test_ref_counting() {
        let dir = temp_stage_dir("refcount");
        let mut layer = LayerC::with_staging_dir(dir).unwrap();

        let id = layer.write_block(b"shared block").unwrap();
        layer.increment_ref(id);
        assert_eq!(layer.blocks.get(&id).unwrap().ref_count, 2);

        layer.decrement_ref(id);
        assert!(layer.blocks.contains_key(&id));
        assert_eq!(layer.read_block(id, 0, 6).unwrap().as_deref(), Some(b"shared".as_slice()));

        layer.decrement_ref(id);
        assert!(!layer.blocks.contains_key(&id));
        assert_eq!(layer.read_block(id, 0, 6).unwrap(), None);
    }

    #[test]
    fn test_clear_truncates_staging_file() {
        let dir = temp_stage_dir("clear");
        let stage_file_path = dir.join("stage.bin");
        let mut layer = LayerC::with_staging_dir(dir).unwrap();

        let payload = [42u8; 4096];
        layer.write_block(&payload).unwrap();
        assert_eq!(std::fs::metadata(&stage_file_path).unwrap().len(), 4096);

        layer.clear();
        assert!(layer.blocks.is_empty());
        assert_eq!(std::fs::metadata(&stage_file_path).unwrap().len(), 0);

        let id = layer.write_block(b"after clear").unwrap();
        assert_eq!(layer.read_block(id, 0, 11).unwrap().as_deref(), Some(b"after clear".as_slice()));
    }

    #[test]
    fn test_drop_cleans_up_staging_dir() {
        let dir = temp_stage_dir("drop");
        {
            let mut layer = LayerC::with_staging_dir(dir.clone()).unwrap();
            layer.write_block(b"ephemeral").unwrap();
            assert!(dir.exists());
        }
        assert!(!dir.exists());
    }

    #[test]
    fn test_multiple_default_instances_isolated() {
        let mut a = LayerC::new().unwrap();
        let mut b = LayerC::new().unwrap();
        assert_ne!(a.stage_dir, b.stage_dir);

        let id_a = a.write_block(b"from a").unwrap();
        let id_b = b.write_block(b"from b").unwrap();
        assert_eq!(a.read_block(id_a, 0, 6).unwrap().as_deref(), Some(b"from a".as_slice()));
        assert_eq!(b.read_block(id_b, 0, 6).unwrap().as_deref(), Some(b"from b".as_slice()));

        let dir_a = a.stage_dir.clone();
        drop(a);
        assert!(!dir_a.exists());
        assert!(b.stage_dir.exists());
    }
}
