use fuser::{FileAttr, FileType};
use jwalk::WalkDir;
use log::{info, warn};
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use std::os::unix::fs::MetadataExt;

pub type Inode = u64;
pub const ROOT_INODE: Inode = 1;
pub const FETCH_BATCH_SIZE: usize = 512;

/// Layer M: Backend Metadata Index
/// Scans the backend and tracks inode metadata with lazy stat loading.
#[derive(Debug, Clone)]
pub struct Metadata {
    pub ino: Inode,
    pub parent: Inode,
    pub name: OsString,
    pub kind: FileType,
    pub size: u64,
    pub mtime: SystemTime,
    pub atime: SystemTime,
    pub ctime: SystemTime,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub stat_fetched: bool, // Flag to enable lazy loading
}

impl Metadata {
    pub fn as_file_attr(&self) -> FileAttr {
        FileAttr {
            ino: self.ino,
            size: self.size,
            blocks: (self.size + 511) / 512,
            atime: self.atime,
            mtime: self.mtime,
            ctime: self.ctime,
            crtime: self.ctime,
            kind: self.kind,
            perm: (self.mode & 0o7777) as u16,
            nlink: if self.kind == FileType::Directory {
                2
            } else {
                1
            },
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: 4096,
        }
    }
}

/// Layer M: Backend Inode Catalog
/// Provides inode lookup, directory structure, and lazy stat fetch support.
pub struct LayerM {
    pub backend_root: PathBuf,
    // Monotonic inode allocator for the in-memory index.
    next_ino: AtomicU64,
    /// Incremented on every `rescan()` so background stat threads bail on stale generations.
    pub generation: u64,
    pub inodes: FxHashMap<Inode, Metadata>,
    pub children: FxHashMap<Inode, Vec<Inode>>,
    pub name_index: FxHashMap<Inode, FxHashMap<OsString, Inode>>,
}

impl LayerM {
    pub fn new<P: AsRef<Path>>(backend_root: P) -> anyhow::Result<Self> {
        let mut layer = Self {
            backend_root: backend_root.as_ref().to_path_buf(),
            next_ino: AtomicU64::new(ROOT_INODE),
            generation: 0,
            inodes: FxHashMap::default(),
            children: FxHashMap::default(),
            name_index: FxHashMap::default(),
        };

        layer.scan_backend()?;
        Ok(layer)
    }

    /// Re-scans the backend directory from disk and atomically replaces the catalog
    /// on success, leaving the existing catalog intact if scanning fails.
    pub fn rescan(&mut self) -> anyhow::Result<()> {
        let fresh = Self::new(&self.backend_root)?;
        self.inodes = fresh.inodes;
        self.children = fresh.children;
        self.name_index = fresh.name_index;
        self.next_ino
            .store(fresh.next_ino.load(Ordering::SeqCst), Ordering::SeqCst);
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    fn allocate_ino(&self) -> Inode {
        self.next_ino.fetch_add(1, Ordering::SeqCst)
    }

    fn scan_backend(&mut self) -> anyhow::Result<()> {
        // Verify backend_root exists and is readable before scanning; jwalk swallows root errors.
        std::fs::read_dir(&self.backend_root)?;

        info!(
            "Layer M: Starting parallel backend scan of {:?}",
            self.backend_root
        );
        let start = std::time::Instant::now();

        let root_meta = Metadata {
            ino: ROOT_INODE,
            parent: ROOT_INODE,
            name: OsString::from(""),
            kind: FileType::Directory,
            size: 4096, // Just a default size for dir
            mtime: SystemTime::now(),
            atime: SystemTime::now(),
            ctime: SystemTime::now(),
            mode: 0o755,
            uid: unsafe { libc::getuid() },
            gid: unsafe { libc::getgid() },
            stat_fetched: true,
        };
        self.inodes.insert(ROOT_INODE, root_meta);
        self.children.insert(ROOT_INODE, Vec::new());
        self.next_ino.store(ROOT_INODE + 1, Ordering::SeqCst);

        let mut path_to_ino: FxHashMap<PathBuf, Inode> = FxHashMap::default();
        path_to_ino.insert(self.backend_root.clone(), ROOT_INODE);

        // We use jwalk which parallelizes the walk and sorts deterministically
        // so LayerM inode IDs remain stable across restarts on an unchanged backend.
        for entry in WalkDir::new(&self.backend_root)
            .skip_hidden(false)
            .sort(true)
        {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    warn!("Layer M: Failed to access entry during scan: {}", e);
                    continue;
                }
            };

            let path = entry.path();
            if path == self.backend_root {
                continue; // Skip root as it's already added
            }
            if path
                .strip_prefix(&self.backend_root)
                .ok()
                .and_then(|rel| rel.components().next())
                .is_some_and(|c| c.as_os_str() == OsStr::new(crate::fuse::STAGING_DIR_NAME))
            {
                continue;
            }

            let parent_path = path.parent().unwrap_or(Path::new("")).to_path_buf();

            let parent_ino = *path_to_ino
                .entry(parent_path)
                .or_insert_with(|| self.allocate_ino());
            let ino = *path_to_ino
                .entry(path.clone())
                .or_insert_with(|| self.allocate_ino());

            let file_type = entry.file_type();
            let kind = if file_type.is_dir() {
                FileType::Directory
            } else if file_type.is_symlink() {
                FileType::Symlink
            } else {
                FileType::RegularFile
            };

            // LAZY LOADING: We do NOT fetch real size or mtime here!
            let meta = Metadata {
                ino,
                parent: parent_ino,
                name: entry.file_name().to_os_string(),
                kind,
                size: if kind == FileType::Directory { 4096 } else { 0 },
                mtime: UNIX_EPOCH,
                atime: UNIX_EPOCH,
                ctime: UNIX_EPOCH,
                mode: if kind == FileType::Directory { 0o755 } else { 0o644 },
                uid: unsafe { libc::getuid() },
                gid: unsafe { libc::getgid() },
                stat_fetched: false,
            };

            let name = meta.name.clone();
            self.inodes.insert(ino, meta);
            self.children.entry(parent_ino).or_default().push(ino);
            if kind == FileType::Directory {
                self.children.entry(ino).or_default();
            }
            self.name_index
                .entry(parent_ino)
                .or_default()
                .insert(name, ino);
        }

        info!(
            "Layer M: Scan complete in {:?}. Loaded {} files/folders.",
            start.elapsed(),
            self.inodes.len()
        );
        Ok(())
    }

    pub fn get_metadata(&self, ino: Inode) -> Option<&Metadata> {
        self.inodes.get(&ino)
    }

    pub fn get_full_path(&self, ino: Inode) -> PathBuf {
        let mut parts = Vec::new();
        let mut current = ino;
        while current != ROOT_INODE {
            if let Some(meta) = self.inodes.get(&current) {
                parts.push(meta.name.clone());
                current = meta.parent;
            } else {
                break;
            }
        }
        parts.reverse();
        let mut path = self.backend_root.clone();
        for p in parts {
            path.push(p);
        }
        path
    }

    pub fn lookup_ino(&self, parent: Inode, name: &OsStr) -> Option<Inode> {
        self.name_index
            .get(&parent)
            .and_then(|m| m.get(name))
            .copied()
    }

    /// Background stat fetch for entries discovered without metadata.
    pub fn start_background_fetch(shared: Arc<RwLock<LayerM>>) {
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            let mut pending = Vec::new();

            // Gather all pending inodes quickly
            let expected_gen = {
                let layer = shared.read();
                for (ino, meta) in &layer.inodes {
                    if !meta.stat_fetched {
                        pending.push(*ino);
                    }
                }
                layer.generation
            };

            // Sort by inode to align with discovery order and mitigate completely random I/O
            pending.sort_unstable();

            let total_pending = pending.len();

            info!(
                "Layer M Background: Fetching stats for {} items...",
                total_pending
            );

            let mut success_count = 0;

            for chunk in pending.chunks(FETCH_BATCH_SIZE) {
                // Fetch stats without locks
                let mut batch = Vec::new();
                for &ino in chunk {
                    let path = {
                        let layer = shared.read();
                        if layer.generation != expected_gen {
                            return;
                        }
                        if layer.inodes.get(&ino).map_or(false, |m| m.stat_fetched) {
                            continue;
                        }
                        layer.get_full_path(ino)
                    };

                    if let Ok(fs_meta) = std::fs::symlink_metadata(&path) {
                        batch.push((ino, fs_meta));
                    }
                }

                success_count += batch.len();

                // Apply batch under one write lock
                if !batch.is_empty() {
                    let mut layer = shared.write();
                    if layer.generation != expected_gen {
                        return;
                    }
                    for (ino, fs_meta) in batch {
                        if let Some(meta) = layer.inodes.get_mut(&ino) {
                            meta.size = fs_meta.len();
                            meta.mtime = fs_meta.modified().unwrap_or(UNIX_EPOCH);
                            meta.atime = fs_meta.accessed().unwrap_or(UNIX_EPOCH);
                            meta.ctime = UNIX_EPOCH + std::time::Duration::new(fs_meta.ctime().max(0) as u64, fs_meta.ctime_nsec().clamp(0, 999_999_999) as u32);
                            meta.mode = fs_meta.mode();
                            meta.uid = fs_meta.uid();
                            meta.gid = fs_meta.gid();
                            meta.stat_fetched = true;
                        }
                    }
                }
            }

            info!(
                "Layer M Background: Processed {} items in {:?} ({} succeeded)",
                total_pending,
                start.elapsed(),
                success_count
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::UNIX_EPOCH;

    fn temp_backend_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mantle_layerm_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_rescan_reflects_backend_changes() {
        let dir = temp_backend_dir("rescan");
        fs::write(dir.join("a.txt"), b"hello").unwrap();

        let mut layer = LayerM::new(&dir).unwrap();
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("a.txt")).is_some());
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("b.txt")).is_none());

        fs::remove_file(dir.join("a.txt")).unwrap();
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("sub").join("b.txt"), b"world").unwrap();

        layer.rescan().unwrap();
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("a.txt")).is_none());
        let sub_ino = layer.lookup_ino(ROOT_INODE, OsStr::new("sub")).unwrap();
        assert!(layer.lookup_ino(sub_ino, OsStr::new("b.txt")).is_some());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_rescan_preserves_catalog_on_error() {
        let dir = temp_backend_dir("rescan_err");
        fs::write(dir.join("keep.txt"), b"data").unwrap();

        let mut layer = LayerM::new(&dir).unwrap();
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("keep.txt")).is_some());

        fs::remove_dir_all(&dir).unwrap();
        assert!(layer.rescan().is_err());
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("keep.txt")).is_some());
    }

    #[test]
    fn test_scan_skips_staging_and_rescan_bumps_generation() {
        let dir = temp_backend_dir("gen_staging");
        fs::create_dir_all(dir.join(crate::fuse::STAGING_DIR_NAME)).unwrap();
        fs::write(dir.join(crate::fuse::STAGING_DIR_NAME).join("temp.bin"), b"x").unwrap();
        fs::write(dir.join("real.txt"), b"ok").unwrap();

        let mut layer = LayerM::new(&dir).unwrap();
        assert_eq!(layer.generation, 0);
        assert!(layer
            .lookup_ino(ROOT_INODE, OsStr::new(crate::fuse::STAGING_DIR_NAME))
            .is_none());
        assert!(layer.lookup_ino(ROOT_INODE, OsStr::new("real.txt")).is_some());

        layer.rescan().unwrap();
        assert_eq!(layer.generation, 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
