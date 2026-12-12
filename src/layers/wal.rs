use crate::layers::extent::{Extent, ExtentList};
use crate::layers::layer_c::CacheBlockMeta;
use crate::layers::layer_f::NewInodeMeta;
use crate::layers::layer_m::{LayerM, ROOT_INODE};
use crate::layers::layer_s::StatOverride;
use crate::layers::MantleOverlay;
use fuser::FileType;
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs::{DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const WAL_MAGIC: &[u8; 8] = b"MNTLWAL1";
const WAL_FILE_NAME: &str = "overlay.wal";

/// Computes standard IEEE CRC32 without external dependencies.
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum NodeRef {
    Root,
    LayerF(u64),
    Backend(PathBuf),
}

impl NodeRef {
    pub fn from_ino(ino: u64, layer_m: &LayerM, layer_f: &crate::layers::layer_f::LayerF) -> Option<Self> {
        if ino == ROOT_INODE {
            Some(NodeRef::Root)
        } else if layer_f.inodes.contains_key(&ino) {
            Some(NodeRef::LayerF(ino))
        } else {
            backend_rel_path(ino, layer_m).map(NodeRef::Backend)
        }
    }
}

pub fn backend_rel_path(ino: u64, layer_m: &LayerM) -> Option<PathBuf> {
    if ino == ROOT_INODE {
        return Some(PathBuf::new());
    }
    layer_m.get_metadata(ino)?;
    let full = layer_m.get_full_path(ino);
    full.strip_prefix(&layer_m.backend_root)
        .ok()
        .map(Path::to_path_buf)
}

pub fn resolve_backend_rel_path(rel: &Path, layer_m: &LayerM) -> Option<u64> {
    let mut curr = ROOT_INODE;
    for comp in rel.components() {
        curr = layer_m.lookup_ino(curr, comp.as_os_str())?;
    }
    Some(curr)
}

fn resolve_node_ref(node: &NodeRef, layer_m: &LayerM) -> Option<u64> {
    match node {
        NodeRef::Root => Some(ROOT_INODE),
        NodeRef::LayerF(ino) => Some(*ino),
        NodeRef::Backend(rel) => resolve_backend_rel_path(rel, layer_m),
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum WalFileType {
    RegularFile,
    Directory,
    Symlink,
    NamedPipe,
    CharDevice,
    BlockDevice,
    Socket,
}

impl From<FileType> for WalFileType {
    fn from(ft: FileType) -> Self {
        match ft {
            FileType::RegularFile => WalFileType::RegularFile,
            FileType::Directory => WalFileType::Directory,
            FileType::Symlink => WalFileType::Symlink,
            FileType::NamedPipe => WalFileType::NamedPipe,
            FileType::CharDevice => WalFileType::CharDevice,
            FileType::BlockDevice => WalFileType::BlockDevice,
            FileType::Socket => WalFileType::Socket,
        }
    }
}

impl From<WalFileType> for FileType {
    fn from(w: WalFileType) -> Self {
        match w {
            WalFileType::RegularFile => FileType::RegularFile,
            WalFileType::Directory => FileType::Directory,
            WalFileType::Symlink => FileType::Symlink,
            WalFileType::NamedPipe => FileType::NamedPipe,
            WalFileType::CharDevice => FileType::CharDevice,
            WalFileType::BlockDevice => FileType::BlockDevice,
            WalFileType::Socket => FileType::Socket,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct WalNewInodeMeta {
    pub name: OsString,
    pub parent: NodeRef,
    pub kind: WalFileType,
    pub size: u64,
    pub mtime: SystemTime,
    pub ctime: SystemTime,
    pub atime: SystemTime,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum WalExtent {
    Backend {
        file_offset: u64,
        rel_path: PathBuf,
        offset: u64,
        length: u64,
    },
    LayerC {
        file_offset: u64,
        cache_id: u64,
        offset: u64,
        length: u64,
    },
}

pub fn extents_to_wal(extents: &[Extent], layer_m: &LayerM) -> Option<Vec<WalExtent>> {
    let mut out = Vec::with_capacity(extents.len());
    for ext in extents {
        match ext {
            Extent::Backend {
                file_offset,
                ino,
                offset,
                length,
            } => {
                let rel_path = backend_rel_path(*ino, layer_m)?;
                out.push(WalExtent::Backend {
                    file_offset: *file_offset,
                    rel_path,
                    offset: *offset,
                    length: *length,
                });
            }
            Extent::LayerC {
                file_offset,
                cache_id,
                offset,
                length,
            } => out.push(WalExtent::LayerC {
                file_offset: *file_offset,
                cache_id: *cache_id,
                offset: *offset,
                length: *length,
            }),
        }
    }
    Some(out)
}

fn wal_to_extents(extents: &[WalExtent], layer_m: &LayerM) -> Option<ExtentList> {
    let mut out = Vec::with_capacity(extents.len());
    for ext in extents {
        match ext {
            WalExtent::Backend {
                file_offset,
                rel_path,
                offset,
                length,
            } => {
                let ino = resolve_backend_rel_path(rel_path, layer_m)?;
                out.push(Extent::Backend {
                    file_offset: *file_offset,
                    ino,
                    offset: *offset,
                    length: *length,
                });
            }
            WalExtent::LayerC {
                file_offset,
                cache_id,
                offset,
                length,
            } => out.push(Extent::LayerC {
                file_offset: *file_offset,
                cache_id: *cache_id,
                offset: *offset,
                length: *length,
            }),
        }
    }
    Some(ExtentList { extents: out })
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct WalStatOverride {
    pub mtime: Option<SystemTime>,
    pub atime: Option<SystemTime>,
    pub ctime: Option<SystemTime>,
    pub size: Option<u64>,
    pub min_valid_size: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
}

impl From<&StatOverride> for WalStatOverride {
    fn from(s: &StatOverride) -> Self {
        Self {
            mtime: s.mtime,
            atime: s.atime,
            ctime: s.ctime,
            size: s.size,
            min_valid_size: s.min_valid_size,
            mode: s.mode,
            uid: s.uid,
            gid: s.gid,
        }
    }
}

impl From<WalStatOverride> for StatOverride {
    fn from(s: WalStatOverride) -> Self {
        Self {
            mtime: s.mtime,
            atime: s.atime,
            ctime: s.ctime,
            size: s.size,
            min_valid_size: s.min_valid_size,
            mode: s.mode,
            uid: s.uid,
            gid: s.gid,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub enum WalOp {
    LayerCPutBlock {
        id: u64,
        file_offset: u64,
        length: u64,
        ref_count: u64,
    },
    LayerCSetRef {
        id: u64,
        ref_count: u64,
    },
    SetLayerFNextIno(u64),
    PutLayerFInode {
        ino: u64,
        meta: Option<WalNewInodeMeta>,
    },
    AddLayerFChild {
        parent: NodeRef,
        name: OsString,
        child: u64,
    },
    RemoveLayerFChild {
        parent: NodeRef,
        name: OsString,
        child: u64,
    },
    PutLayerFExtents {
        ino: u64,
        extents: Option<Vec<WalExtent>>,
    },
    PutLayerFSymlink {
        ino: u64,
        target: Option<PathBuf>,
    },
    PutLayerDModified {
        rel_path: PathBuf,
        extents: Option<Vec<WalExtent>>,
    },
    PutLayerDDep {
        layer_f_ino: u64,
        extents: Option<Vec<WalExtent>>,
    },
    PutLayerDRedirect {
        layer_f_ino: u64,
        old_rel_path: Option<PathBuf>,
    },
    MarkDeleted {
        rel_path: PathBuf,
    },
    MarkTombstoned {
        rel_path: PathBuf,
    },
    PutLayerSOverride {
        rel_path: PathBuf,
        stat: Option<WalStatOverride>,
    },
}

pub struct OverlayWal {
    file: File,
    path: PathBuf,
}

#[cfg(test)]
impl OverlayWal {
    pub(crate) fn reopen_readonly_for_test(&mut self) -> io::Result<()> {
        self.file = OpenOptions::new().read(true).open(&self.path)?;
        Ok(())
    }
}

impl OverlayWal {
    pub fn open(state_dir: &Path) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(state_dir)?;
        std::fs::set_permissions(state_dir, Permissions::from_mode(0o700))?;

        let path = state_dir.join(WAL_FILE_NAME);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .open(&path)?;
        std::fs::set_permissions(&path, Permissions::from_mode(0o600))?;

        let len = file.metadata()?.len();
        if len == 0 {
            file.write_all(WAL_MAGIC)?;
            file.sync_all()?;
            File::open(state_dir)?.sync_all()?;
        }

        Ok(Self { file, path })
    }

    /// Appends one CRC32-framed batch to `overlay.wal` (buffered in the OS page
    /// cache until `sync()` / FUSE `fsync` or `fsyncdir`), rolling back any partial
    /// write if `write_all` fails.
    pub fn append_batch(&mut self, ops: &[WalOp]) -> io::Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let payload = bincode::serialize(ops)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "WAL batch too large"))?;
        let checksum = crc32(&payload);

        let mut frame = Vec::with_capacity(8 + payload.len());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&checksum.to_le_bytes());
        frame.extend_from_slice(&payload);

        let prev_len = self.file.seek(SeekFrom::End(0))?;
        if let Err(e) = self.file.write_all(&frame) {
            let _ = self.file.set_len(prev_len);
            return Err(e);
        }
        Ok(())
    }

    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
    }

    pub fn clear(&mut self) -> io::Result<()> {
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(WAL_MAGIC)?;
        self.file.sync_all()
    }

    /// Replays all valid CRC-verified batches in `overlay.wal` into `overlay`
    /// and truncates any incomplete torn tail frame.
    pub fn replay_into(&mut self, overlay: &MantleOverlay, layer_m: &LayerM) -> io::Result<usize> {
        self.file.seek(SeekFrom::Start(0))?;
        let mut data = Vec::new();
        self.file.read_to_end(&mut data)?;

        if data.is_empty() {
            self.clear()?;
            return Ok(0);
        }
        if data.len() < WAL_MAGIC.len() || &data[..WAL_MAGIC.len()] != WAL_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid WAL header in {:?}", self.path),
            ));
        }

        let mut cursor = WAL_MAGIC.len();
        let mut valid_end = cursor;
        let mut batch_count = 0usize;

        let mut layer_c = overlay.layer_c.write();
        let mut layer_f = overlay.layer_f.write();
        let mut layer_d = overlay.layer_d.write();
        let mut layer_a = overlay.layer_a.write();
        let mut layer_t = overlay.layer_t.write();
        let mut layer_s = overlay.layer_s.write();

        let mut max_cache_id = 0u64;
        let mut max_cache_end = 0u64;
        let mut max_layer_f_ino = 1_000_000_000u64;

        while cursor + 8 <= data.len() {
            let len = u32::from_le_bytes(data[cursor..cursor + 4].try_into().unwrap()) as usize;
            let expected_crc = u32::from_le_bytes(data[cursor + 4..cursor + 8].try_into().unwrap());
            let payload_start = cursor + 8;
            let Some(payload_end) = payload_start.checked_add(len) else {
                break;
            };
            if payload_end > data.len() {
                warn!("Truncating torn tail frame in {:?}", self.path);
                break;
            }
            let payload = &data[payload_start..payload_end];
            if crc32(payload) != expected_crc {
                warn!("Truncating corrupted/torn CRC frame in {:?}", self.path);
                break;
            }
            let ops: Vec<WalOp> = bincode::deserialize(payload)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            for op in ops {
                match op {
                    WalOp::LayerCPutBlock {
                        id,
                        file_offset,
                        length,
                        ref_count,
                    } => {
                        max_cache_id = max_cache_id.max(id);
                        max_cache_end = max_cache_end.max(file_offset.saturating_add(length));
                        layer_c.restore_block(
                            id,
                            CacheBlockMeta {
                                ref_count,
                                file_offset,
                                length,
                            },
                        );
                    }
                    WalOp::LayerCSetRef { id, ref_count } => {
                        if ref_count == 0 {
                            layer_c.blocks.remove(&id);
                        } else if let Some(m) = layer_c.blocks.get_mut(&id) {
                            m.ref_count = ref_count;
                        }
                    }
                    WalOp::SetLayerFNextIno(next) => {
                        max_layer_f_ino = max_layer_f_ino.max(next);
                    }
                    WalOp::PutLayerFInode { ino, meta } => {
                        max_layer_f_ino = max_layer_f_ino.max(ino.saturating_add(1));
                        match meta {
                            Some(m) => {
                                let parent = resolve_node_ref(&m.parent, layer_m).ok_or_else(|| {
                                    io::Error::new(
                                        io::ErrorKind::NotFound,
                                        format!("WAL parent {:?} missing in backend", m.parent),
                                    )
                                })?;
                                layer_f.inodes.insert(
                                    ino,
                                    NewInodeMeta {
                                        name: m.name,
                                        parent,
                                        kind: m.kind.into(),
                                        size: m.size,
                                        mtime: m.mtime,
                                        ctime: m.ctime,
                                        atime: m.atime,
                                        mode: m.mode,
                                        uid: m.uid,
                                        gid: m.gid,
                                    },
                                );
                            }
                            None => {
                                layer_f.inodes.remove(&ino);
                            }
                        }
                    }
                    WalOp::AddLayerFChild { parent, name, child } => {
                        let p_ino = resolve_node_ref(&parent, layer_m).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "WAL AddLayerFChild parent missing")
                        })?;
                        if let Some(prev) = layer_f
                            .name_index
                            .get(&p_ino)
                            .and_then(|m| m.get(&name))
                            .copied()
                        {
                            layer_f.remove_child(p_ino, prev, &name);
                        }
                        layer_f.add_child(p_ino, child, name);
                    }
                    WalOp::RemoveLayerFChild { parent, name, child } => {
                        if let Some(p_ino) = resolve_node_ref(&parent, layer_m) {
                            layer_f.remove_child(p_ino, child, &name);
                        }
                    }
                    WalOp::PutLayerFExtents { ino, extents } => match extents {
                        Some(exts) => {
                            let list = wal_to_extents(&exts, layer_m).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::NotFound, "WAL extent backend missing")
                            })?;
                            layer_f.file_extents.insert(ino, list);
                        }
                        None => {
                            layer_f.file_extents.remove(&ino);
                        }
                    },
                    WalOp::PutLayerFSymlink { ino, target } => match target {
                        Some(t) => {
                            layer_f.symlink_targets.insert(ino, t);
                        }
                        None => {
                            layer_f.symlink_targets.remove(&ino);
                        }
                    },
                    WalOp::PutLayerDModified { rel_path, extents } => {
                        let ino = resolve_backend_rel_path(&rel_path, layer_m).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "WAL LayerD modified path missing")
                        })?;
                        match extents {
                            Some(exts) => {
                                let list = wal_to_extents(&exts, layer_m).ok_or_else(|| {
                                    io::Error::new(io::ErrorKind::NotFound, "WAL extent backend missing")
                                })?;
                                layer_d.modified_extents.insert(ino, list);
                            }
                            None => {
                                layer_d.modified_extents.remove(&ino);
                            }
                        }
                    }
                    WalOp::PutLayerDDep {
                        layer_f_ino,
                        extents,
                    } => match extents {
                        Some(exts) => {
                            let list = wal_to_extents(&exts, layer_m).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::NotFound, "WAL dep backend missing")
                            })?;
                            layer_d.dependencies.insert(layer_f_ino, list);
                        }
                        None => {
                            layer_d.dependencies.remove(&layer_f_ino);
                        }
                    },
                    WalOp::PutLayerDRedirect {
                        layer_f_ino,
                        old_rel_path,
                    } => match old_rel_path {
                        Some(rel) => {
                            let old_ino = resolve_backend_rel_path(&rel, layer_m).ok_or_else(|| {
                                io::Error::new(io::ErrorKind::NotFound, "WAL redirect source missing")
                            })?;
                            layer_d.directory_redirects.insert(layer_f_ino, old_ino);
                        }
                        None => {
                            layer_d.directory_redirects.remove(&layer_f_ino);
                        }
                    },
                    WalOp::MarkDeleted { rel_path } => {
                        let ino = resolve_backend_rel_path(&rel_path, layer_m).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "WAL deleted path missing")
                        })?;
                        layer_a.mark_deleted(ino);
                    }
                    WalOp::MarkTombstoned { rel_path } => {
                        let ino = resolve_backend_rel_path(&rel_path, layer_m).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "WAL tombstoned path missing")
                        })?;
                        layer_t.tombstone(ino);
                    }
                    WalOp::PutLayerSOverride { rel_path, stat } => {
                        let ino = resolve_backend_rel_path(&rel_path, layer_m).ok_or_else(|| {
                            io::Error::new(io::ErrorKind::NotFound, "WAL LayerS path missing")
                        })?;
                        match stat {
                            Some(s) => {
                                layer_s.overrides.insert(ino, s.into());
                            }
                            None => {
                                layer_s.overrides.remove(&ino);
                            }
                        }
                    }
                }
            }

            cursor = payload_end;
            valid_end = cursor;
            batch_count += 1;
        }

        if valid_end < data.len() {
            self.file.set_len(valid_end as u64)?;
            self.file.sync_all()?;
        }

        layer_f.set_next_ino(max_layer_f_ino);
        layer_c.restore_cursors(max_cache_id + 1, max_cache_end);

        if batch_count > 0 {
            info!("Replayed {} WAL batches from {:?}", batch_count, self.path);
        }
        Ok(batch_count)
    }
}

/// Derives a deterministic default NVMe state directory for a given `source_dir`.
pub fn default_state_dir(source_dir: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(source_dir).unwrap_or_else(|_| PathBuf::from(source_dir));
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for b in canonical.as_os_str().as_encoded_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("mantle").join("mounts").join(format!("{:016x}", hash))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layers::flush::{flush_to_backend, FlushOutcome};
    use parking_lot::RwLock;
    use std::ffi::OsStr;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mantle_wal_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_wal_replay_survives_restart_and_flushes_to_backend() {
        let backend = temp_dir("backend");
        let state_dir = temp_dir("state");
        std::fs::write(backend.join("orig.txt"), b"0123456789").unwrap();
        std::fs::write(backend.join("del.txt"), b"remove_me").unwrap();
        std::fs::create_dir_all(backend.join("old_dir")).unwrap();
        std::fs::write(backend.join("old_dir").join("inside.txt"), b"inside").unwrap();

        // Session 1: write LayerC blocks + record LayerF/LayerD/LayerA/LayerT/LayerS in WAL, then drop!
        {
            let layer_m = LayerM::new(&backend).unwrap();
            let overlay = MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m, false).unwrap();

            let cid_new = overlay.layer_c.write().write_block(b"hello nvme").unwrap();
            let cid_mod = overlay.layer_c.write().write_block(b"PATCH").unwrap();
            let now = SystemTime::now();
            let new_ino = overlay.layer_f.write().allocate_inode();

            let orig_ino = layer_m.lookup_ino(ROOT_INODE, OsStr::new("orig.txt")).unwrap();
            let del_ino = layer_m.lookup_ino(ROOT_INODE, OsStr::new("del.txt")).unwrap();
            let old_dir_ino = layer_m.lookup_ino(ROOT_INODE, OsStr::new("old_dir")).unwrap();

            let mut ops = Vec::new();
            {
                let lc = overlay.layer_c.read();
                let m1 = lc.blocks.get(&cid_new).unwrap();
                ops.push(WalOp::LayerCPutBlock {
                    id: cid_new,
                    file_offset: m1.file_offset,
                    length: m1.length,
                    ref_count: m1.ref_count,
                });
                let m2 = lc.blocks.get(&cid_mod).unwrap();
                ops.push(WalOp::LayerCPutBlock {
                    id: cid_mod,
                    file_offset: m2.file_offset,
                    length: m2.length,
                    ref_count: m2.ref_count,
                });
            }
            ops.push(WalOp::PutLayerFInode {
                ino: new_ino,
                meta: Some(WalNewInodeMeta {
                    name: "fresh.txt".into(),
                    parent: NodeRef::Root,
                    kind: WalFileType::RegularFile,
                    size: 10,
                    mtime: now,
                    ctime: now,
                    atime: now,
                    mode: 0o644,
                    uid: unsafe { libc::getuid() },
                    gid: unsafe { libc::getgid() },
                }),
            });
            ops.push(WalOp::AddLayerFChild {
                parent: NodeRef::Root,
                name: "fresh.txt".into(),
                child: new_ino,
            });
            ops.push(WalOp::PutLayerFExtents {
                ino: new_ino,
                extents: Some(vec![WalExtent::LayerC {
                    file_offset: 0,
                    cache_id: cid_new,
                    offset: 0,
                    length: 10,
                }]),
            });
            ops.push(WalOp::PutLayerDModified {
                rel_path: PathBuf::from("orig.txt"),
                extents: Some(vec![WalExtent::LayerC {
                    file_offset: 2,
                    cache_id: cid_mod,
                    offset: 0,
                    length: 5,
                }]),
            });
            ops.push(WalOp::PutLayerSOverride {
                rel_path: PathBuf::from("orig.txt"),
                stat: Some(WalStatOverride {
                    mode: Some(0o600),
                    ..Default::default()
                }),
            });
            ops.push(WalOp::MarkDeleted {
                rel_path: PathBuf::from("del.txt"),
            });
            ops.push(WalOp::MarkTombstoned {
                rel_path: PathBuf::from("old_dir"),
            });
            ops.push(WalOp::PutLayerFInode {
                ino: old_dir_ino,
                meta: Some(WalNewInodeMeta {
                    name: "new_dir".into(),
                    parent: NodeRef::Root,
                    kind: WalFileType::Directory,
                    size: 4096,
                    mtime: now,
                    ctime: now,
                    atime: now,
                    mode: 0o755,
                    uid: unsafe { libc::getuid() },
                    gid: unsafe { libc::getgid() },
                }),
            });
            ops.push(WalOp::AddLayerFChild {
                parent: NodeRef::Root,
                name: "new_dir".into(),
                child: old_dir_ino,
            });
            ops.push(WalOp::PutLayerDRedirect {
                layer_f_ino: old_dir_ino,
                old_rel_path: Some(PathBuf::from("old_dir")),
            });
            let _ = (orig_ino, del_ino);

            overlay.log_wal(&ops).unwrap();
            overlay.sync_wal().unwrap();
        }

        // Session 2: append torn tail bytes to overlay.wal, then replay and flush!
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(state_dir.join(WAL_FILE_NAME))
                .unwrap();
            f.write_all(&[99, 0, 0, 0, 0xde, 0xad, 0xbe, 0xef, 1, 2, 3]).unwrap();
        }

        let layer_m = Arc::new(RwLock::new(LayerM::new(&backend).unwrap()));
        let overlay = Arc::new(
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m.read(), false).unwrap(),
        );
        let lock = Arc::new(RwLock::new(()));

        assert_eq!(
            flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
            FlushOutcome::Committed
        );
        assert_eq!(std::fs::read(backend.join("fresh.txt")).unwrap(), b"hello nvme");
        assert_eq!(std::fs::read(backend.join("orig.txt")).unwrap(), b"01PATCH789");
        assert!(!backend.join("del.txt").exists());
        assert!(!backend.join("old_dir").exists());
        assert_eq!(std::fs::read(backend.join("new_dir").join("inside.txt")).unwrap(), b"inside");

        // After flush, WAL and stage.bin are cleared so a subsequent restart replays 0 batches.
        let layer_m2 = LayerM::new(&backend).unwrap();
        let overlay2 = MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m2, false).unwrap();
        assert!(overlay2.layer_f.read().inodes.is_empty());
        assert!(overlay2.layer_c.read().blocks.is_empty());

        let _ = std::fs::remove_dir_all(&backend);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn test_live_resume_clears_wal_and_prevents_double_replay() {
        use crate::layers::extent::ExtentList;
        use crate::layers::flush::{resume_flush_live, ResumeOutcome};
        use crate::layers::layer_f::NewInodeMeta;

        let backend = temp_dir("live_resume_wal_backend");
        let state_dir = temp_dir("live_resume_wal_state");
        std::fs::create_dir_all(backend.join("src_dir")).unwrap();
        std::fs::write(backend.join("src_dir").join("ok.txt"), b"ok").unwrap();
        std::fs::write(backend.join("src_dir").join("dup.txt"), b"from_src").unwrap();
        std::fs::create_dir_all(backend.join("dst_dir")).unwrap();
        std::fs::write(backend.join("dst_dir").join("dup.txt"), b"from_dst").unwrap();

        let layer_m = Arc::new(RwLock::new(LayerM::new(&backend).unwrap()));
        let overlay = Arc::new(
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m.read(), false).unwrap(),
        );
        let lock = Arc::new(RwLock::new(()));

        // Record both a redirect and a new LayerF file in the WAL.
        let src_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("src_dir")).unwrap();
        let now = SystemTime::now();
        overlay.layer_t.write().tombstone(src_ino);
        {
            let mut lf = overlay.layer_f.write();
            lf.inodes.insert(
                src_ino,
                NewInodeMeta {
                    name: "dst_dir".into(),
                    parent: ROOT_INODE,
                    kind: FileType::Directory,
                    size: 4096,
                    mtime: now,
                    ctime: now,
                    atime: now,
                    mode: 0o755,
                    uid: unsafe { libc::getuid() },
                    gid: unsafe { libc::getgid() },
                },
            );
            lf.add_child(ROOT_INODE, src_ino, "dst_dir".into());
        }
        overlay.layer_d.write().add_redirect(src_ino, src_ino);
        let cid = overlay.layer_c.write().write_block(b"wal_data").unwrap();
        let f_ino = overlay.layer_f.write().allocate_inode();
        {
            let mut lf = overlay.layer_f.write();
            lf.inodes.insert(
                f_ino,
                NewInodeMeta {
                    name: "extra.txt".into(),
                    parent: ROOT_INODE,
                    kind: FileType::RegularFile,
                    size: 8,
                    mtime: now,
                    ctime: now,
                    atime: now,
                    mode: 0o644,
                    uid: unsafe { libc::getuid() },
                    gid: unsafe { libc::getgid() },
                },
            );
            lf.add_child(ROOT_INODE, f_ino, "extra.txt".into());
            lf.file_extents.insert(
                f_ino,
                ExtentList {
                    extents: vec![Extent::LayerC {
                        file_offset: 0,
                        cache_id: cid,
                        offset: 0,
                        length: 8,
                    }],
                },
            );
        }
        overlay
            .log_wal(&[
                WalOp::MarkTombstoned {
                    rel_path: PathBuf::from("src_dir"),
                },
                WalOp::PutLayerDRedirect {
                    layer_f_ino: src_ino,
                    old_rel_path: Some(PathBuf::from("src_dir")),
                },
                WalOp::PutLayerFInode {
                    ino: f_ino,
                    meta: Some(WalNewInodeMeta {
                        name: "extra.txt".into(),
                        parent: NodeRef::Root,
                        kind: WalFileType::RegularFile,
                        size: 8,
                        mtime: now,
                        ctime: now,
                        atime: now,
                        mode: 0o644,
                        uid: unsafe { libc::getuid() },
                        gid: unsafe { libc::getgid() },
                    }),
                },
            ])
            .unwrap();

        // Step 3 fails on merge collision; manifest + WAL both remain.
        assert_eq!(
            flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
            FlushOutcome::Failed
        );

        // Resolve collision and resume live -> must clear WAL before unlinking manifest.
        std::fs::remove_file(backend.join("dst_dir").join("dup.txt")).unwrap();
        assert_eq!(
            resume_flush_live(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
            ResumeOutcome::Resumed
        );
        assert_eq!(std::fs::read(backend.join("extra.txt")).unwrap(), b"wal_data");

        // Restarting from the same NVMe state_dir must replay 0 batches.
        let layer_m2 = LayerM::new(&backend).unwrap();
        let overlay2 =
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m2, false).unwrap();
        assert!(overlay2.layer_f.read().inodes.is_empty());
        assert!(overlay2.layer_d.read().directory_redirects.is_empty());
        assert!(overlay2.layer_t.read().tombstoned_inodes.is_empty());
        assert!(overlay2.layer_c.read().blocks.is_empty());

        let _ = std::fs::remove_dir_all(&backend);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn test_wal_degraded_rejects_writes_and_sync_until_cleared() {
        let backend = temp_dir("wal_degraded_backend");
        let state_dir = temp_dir("wal_degraded_state");
        let layer_m = LayerM::new(&backend).unwrap();
        let overlay =
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m, false).unwrap();

        assert!(!overlay.is_wal_degraded());
        // Replace the underlying WAL file handle with a read-only handle to force append error.
        {
            let ro = OpenOptions::new()
                .read(true)
                .open(state_dir.join(WAL_FILE_NAME))
                .unwrap();
            let mut wal_guard = overlay.wal.write();
            wal_guard.as_mut().unwrap().file = ro;
        }

        let op = WalOp::SetLayerFNextIno(1_000_000_005);
        assert!(overlay.log_wal(&[op.clone()]).is_err());
        assert!(overlay.is_wal_degraded());
        assert!(overlay.log_wal(&[op]).is_err());
        assert!(overlay.sync_wal().is_err());

        let lm_arc = Arc::new(RwLock::new(layer_m));
        let ov_arc = Arc::new(overlay);
        let lk = Arc::new(RwLock::new(()));
        assert_eq!(
            flush_to_backend(backend.to_str().unwrap(), &lm_arc, &ov_arc, &lk),
            FlushOutcome::Failed
        );

        // Reopen writable handle and clear_wal() -> degraded state resets.
        {
            let rw = OpenOptions::new()
                .read(true)
                .write(true)
                .open(state_dir.join(WAL_FILE_NAME))
                .unwrap();
            ov_arc.wal.write().as_mut().unwrap().file = rw;
        }
        ov_arc.clear_wal().unwrap();
        assert!(!ov_arc.is_wal_degraded());
        assert!(ov_arc.sync_wal().is_ok());

        let _ = std::fs::remove_dir_all(&backend);
        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn test_wal_symlink_replay_and_flush() {
        let backend = temp_dir("wal_symlink_backend");
        let state_dir = temp_dir("wal_symlink_state");

        {
            let layer_m = LayerM::new(&backend).unwrap();
            let overlay =
                MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m, false).unwrap();
            let now = SystemTime::now();
            let ino = overlay.layer_f.write().allocate_inode();
            overlay
                .log_wal(&[
                    WalOp::PutLayerFInode {
                        ino,
                        meta: Some(WalNewInodeMeta {
                            name: "my_link".into(),
                            parent: NodeRef::Root,
                            kind: WalFileType::Symlink,
                            size: 13,
                            mtime: now,
                            ctime: now,
                            atime: now,
                            mode: 0o777,
                            uid: unsafe { libc::getuid() },
                            gid: unsafe { libc::getgid() },
                        }),
                    },
                    WalOp::PutLayerFSymlink {
                        ino,
                        target: Some(PathBuf::from("target/sub.txt")),
                    },
                    WalOp::AddLayerFChild {
                        parent: NodeRef::Root,
                        name: "my_link".into(),
                        child: ino,
                    },
                ])
                .unwrap();
            overlay.sync_wal().unwrap();
        }

        let layer_m = Arc::new(RwLock::new(LayerM::new(&backend).unwrap()));
        let overlay = Arc::new(
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m.read(), false).unwrap(),
        );
        let lock = Arc::new(RwLock::new(()));
        assert_eq!(
            flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
            FlushOutcome::Committed
        );
        let meta = std::fs::symlink_metadata(backend.join("my_link")).unwrap();
        assert!(meta.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(backend.join("my_link")).unwrap(),
            PathBuf::from("target/sub.txt")
        );

        let _ = std::fs::remove_dir_all(&backend);
        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
