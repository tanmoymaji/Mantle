use crate::layers::{LayerM, MantleOverlay};
use fuser::{FileAttr, FileType, Filesystem, ReplyAttr, ReplyDirectory, ReplyEntry, Request};
use parking_lot::RwLock;
use std::ffi::OsStr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub mod ops;

pub(crate) const TTL: Duration = Duration::from_secs(1);

pub(crate) fn create_file_attr(
    ino: u64,
    size: u64,
    kind: FileType,
    mtime: SystemTime,
    ctime: SystemTime,
    atime: SystemTime,
    mode: u16,
    uid: u32,
    gid: u32,
) -> FileAttr {
    FileAttr {
        ino,
        size,
        blocks: (size + 511) / 512,
        atime,
        mtime,
        ctime,
        crtime: ctime,
        kind,
        perm: mode,
        nlink: if kind == FileType::Directory { 2 } else { 1 },
        uid,
        gid,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

pub const STAGING_DIR_NAME: &str = ".mantle_staging";

enum ParentTimesPrev {
    LayerF(SystemTime, SystemTime),
    LayerS(Option<crate::layers::layer_s::StatOverride>),
}

pub struct MantleFS {
    pub(crate) layer_m: Arc<RwLock<LayerM>>,
    pub(crate) overlay: Arc<MantleOverlay>,
    pub(crate) global_lock: Arc<RwLock<()>>,
}

impl MantleFS {
    pub fn new(
        layer_m: Arc<RwLock<LayerM>>,
        overlay: Arc<MantleOverlay>,
        global_lock: Arc<RwLock<()>>,
    ) -> Self {
        MantleFS {
            layer_m,
            overlay,
            global_lock,
        }
    }

    pub(crate) fn ensure_stat_fetched(&self, ino: u64) {
        let (path, needs_fetch) = {
            let layer = self.layer_m.read();
            if let Some(meta) = layer.inodes.get(&ino) {
                if meta.stat_fetched {
                    return;
                }
                (layer.get_full_path(ino), true)
            } else {
                return; // Inode doesn't exist
            }
        };

        if needs_fetch {
            if let Ok(fs_meta) = std::fs::symlink_metadata(&path) {
                use std::os::unix::fs::MetadataExt;
                let mut layer = self.layer_m.write();
                if let Some(meta) = layer.inodes.get_mut(&ino) {
                    meta.size = fs_meta.len();
                    meta.mtime = fs_meta.modified().unwrap_or(UNIX_EPOCH);
                    meta.atime = fs_meta.accessed().unwrap_or(UNIX_EPOCH);
                    meta.ctime = UNIX_EPOCH
                        + std::time::Duration::new(
                            fs_meta.ctime().max(0) as u64,
                            fs_meta.ctime_nsec().clamp(0, 999_999_999) as u32,
                        );
                    meta.mode = fs_meta.mode();
                    meta.uid = fs_meta.uid();
                    meta.gid = fs_meta.gid();
                    meta.stat_fetched = true;
                }
            }
        }
    }

    pub(crate) fn wal_node_ref(&self, ino: u64) -> Option<crate::layers::wal::NodeRef> {
        let layer_m = self.layer_m.read();
        let layer_f = self.overlay.layer_f.read();
        crate::layers::wal::NodeRef::from_ino(ino, &layer_m, &layer_f)
    }

    pub(crate) fn wal_push_layer_f_inode(
        &self,
        ino: u64,
        ops: &mut Vec<crate::layers::wal::WalOp>,
    ) {
        use crate::layers::wal::{NodeRef, WalNewInodeMeta, WalOp};
        let layer_m = self.layer_m.read();
        let layer_f = self.overlay.layer_f.read();
        let meta = layer_f.inodes.get(&ino).and_then(|m| {
            let parent = NodeRef::from_ino(m.parent, &layer_m, &layer_f)?;
            Some(WalNewInodeMeta {
                name: m.name.clone(),
                parent,
                kind: m.kind.into(),
                size: m.size,
                mtime: m.mtime,
                ctime: m.ctime,
                atime: m.atime,
                mode: m.mode,
                uid: m.uid,
                gid: m.gid,
            })
        });
        ops.push(WalOp::PutLayerFInode { ino, meta });
    }

    pub(crate) fn wal_push_layer_f_extents(
        &self,
        ino: u64,
        ops: &mut Vec<crate::layers::wal::WalOp>,
    ) {
        use crate::layers::wal::{extents_to_wal, WalOp};
        let layer_m = self.layer_m.read();
        let layer_f = self.overlay.layer_f.read();
        let extents = layer_f
            .file_extents
            .get(&ino)
            .and_then(|list| extents_to_wal(&list.extents, &layer_m));
        ops.push(WalOp::PutLayerFExtents { ino, extents });
    }

    pub(crate) fn wal_push_layer_d_modified(
        &self,
        ino: u64,
        ops: &mut Vec<crate::layers::wal::WalOp>,
    ) {
        use crate::layers::wal::{backend_rel_path, extents_to_wal, WalOp};
        let layer_m = self.layer_m.read();
        let Some(rel_path) = backend_rel_path(ino, &layer_m) else {
            return;
        };
        let layer_d = self.overlay.layer_d.read();
        let extents = layer_d
            .modified_extents
            .get(&ino)
            .and_then(|list| extents_to_wal(&list.extents, &layer_m));
        ops.push(WalOp::PutLayerDModified { rel_path, extents });
    }

    pub(crate) fn wal_push_layer_s(&self, ino: u64, ops: &mut Vec<crate::layers::wal::WalOp>) {
        use crate::layers::wal::{backend_rel_path, WalOp, WalStatOverride};
        let layer_m = self.layer_m.read();
        let Some(rel_path) = backend_rel_path(ino, &layer_m) else {
            return;
        };
        let layer_s = self.overlay.layer_s.read();
        let stat = layer_s.overrides.get(&ino).map(WalStatOverride::from);
        ops.push(WalOp::PutLayerSOverride { rel_path, stat });
    }

    pub(crate) fn wal_push_layer_c_block(
        &self,
        id: u64,
        ops: &mut Vec<crate::layers::wal::WalOp>,
    ) {
        let layer_c = self.overlay.layer_c.read();
        if let Some(m) = layer_c.blocks.get(&id) {
            ops.push(crate::layers::wal::WalOp::LayerCPutBlock {
                id,
                file_offset: m.file_offset,
                length: m.length,
                ref_count: m.ref_count,
            });
        }
    }

    pub(crate) fn rollback_new_layer_f_entry(&self, parent: u64, ino: u64, name: &OsStr) {
        let mut layer_f = self.overlay.layer_f.write();
        layer_f.remove_child(parent, ino, name);
        layer_f.inodes.remove(&ino);
        layer_f.symlink_targets.remove(&ino);
    }

    fn apply_parent_times(&self, parent_ino: u64) -> (bool, ParentTimesPrev) {
        let now = SystemTime::now();
        {
            let mut layer_f = self.overlay.layer_f.write();
            if let Some(meta) = layer_f.inodes.get_mut(&parent_ino) {
                let prev = ParentTimesPrev::LayerF(meta.mtime, meta.ctime);
                meta.mtime = now;
                meta.ctime = now;
                return (true, prev);
            }
        }
        let mut layer_s = self.overlay.layer_s.write();
        let prev = ParentTimesPrev::LayerS(layer_s.overrides.get(&parent_ino).cloned());
        let entry = layer_s
            .overrides
            .entry(parent_ino)
            .or_insert_with(crate::layers::layer_s::StatOverride::default);
        entry.mtime = Some(now);
        entry.ctime = Some(now);
        (false, prev)
    }

    fn restore_parent_times(&self, parent_ino: u64, prev: ParentTimesPrev) {
        match prev {
            ParentTimesPrev::LayerF(mtime, ctime) => {
                if let Some(meta) = self.overlay.layer_f.write().inodes.get_mut(&parent_ino) {
                    meta.mtime = mtime;
                    meta.ctime = ctime;
                }
            }
            ParentTimesPrev::LayerS(prev_override) => {
                let mut layer_s = self.overlay.layer_s.write();
                match prev_override {
                    Some(stat) => {
                        layer_s.overrides.insert(parent_ino, stat);
                    }
                    None => {
                        layer_s.overrides.remove(&parent_ino);
                    }
                }
            }
        }
    }

    fn push_parent_times_wal(
        &self,
        parent_ino: u64,
        in_layer_f: bool,
        ops: &mut Vec<crate::layers::wal::WalOp>,
    ) {
        if in_layer_f {
            self.wal_push_layer_f_inode(parent_ino, ops);
        } else {
            self.wal_push_layer_s(parent_ino, ops);
        }
    }

    pub(crate) fn commit_new_layer_f_entry(
        &self,
        parent: u64,
        ino: u64,
        name: &OsStr,
        extra_ops: Vec<crate::layers::wal::WalOp>,
    ) -> std::io::Result<()> {
        let has_wal = self.overlay.wal.read().is_some();
        let p_ref = if has_wal {
            let Some(p_ref) = self.wal_node_ref(parent) else {
                self.rollback_new_layer_f_entry(parent, ino, name);
                return Err(std::io::Error::other("missing WAL node reference for parent"));
            };
            Some(p_ref)
        } else {
            None
        };

        let (in_layer_f, prev_parent) = self.apply_parent_times(parent);

        if let Some(p_ref) = p_ref {
            let mut ops = Vec::with_capacity(3 + extra_ops.len());
            self.wal_push_layer_f_inode(ino, &mut ops);
            ops.extend(extra_ops);
            ops.push(crate::layers::wal::WalOp::AddLayerFChild {
                parent: p_ref,
                name: name.to_os_string(),
                child: ino,
            });
            self.push_parent_times_wal(parent, in_layer_f, &mut ops);
            if let Err(e) = self.overlay.log_wal(&ops) {
                self.rollback_new_layer_f_entry(parent, ino, name);
                self.restore_parent_times(parent, prev_parent);
                return Err(e);
            }
        }
        Ok(())
    }

    pub(crate) fn update_parent_times(&self, parent_ino: u64) -> std::io::Result<()> {
        let (in_layer_f, _) = self.apply_parent_times(parent_ino);
        if self.overlay.wal.read().is_some() {
            let mut ops = Vec::new();
            self.push_parent_times_wal(parent_ino, in_layer_f, &mut ops);
            self.overlay.log_wal(&ops)?;
        }
        Ok(())
    }

    pub(crate) fn resolve_backend_parent(&self, ino: u64) -> u64 {
        let layer_d = self.overlay.layer_d.read();
        layer_d
            .directory_redirects
            .get(&ino)
            .copied()
            .unwrap_or(ino)
    }

    pub(crate) fn apply_ref_actions(
        &self,
        actions: Vec<crate::layers::extent::RefAction>,
    ) -> std::io::Result<()> {
        if actions.is_empty() {
            return Ok(());
        }
        use crate::layers::extent::RefAction;
        use crate::layers::wal::WalOp;
        let has_wal = self.overlay.wal.read().is_some();
        let mut ops = Vec::new();
        {
            let mut layer_c = self.overlay.layer_c.write();
            for action in actions {
                let id = match action {
                    RefAction::Increment(id) => {
                        layer_c.increment_ref(id);
                        id
                    }
                    RefAction::Decrement(id) => {
                        layer_c.decrement_ref(id);
                        id
                    }
                };
                if has_wal {
                    let ref_count = layer_c.blocks.get(&id).map_or(0, |m| m.ref_count);
                    ops.push(WalOp::LayerCSetRef { id, ref_count });
                }
            }
        }
        if !ops.is_empty() {
            self.overlay.log_wal(&ops)?;
        }
        Ok(())
    }

    pub(crate) fn entry_exists(&self, parent: u64, name: &OsStr) -> bool {
        {
            let layer_f = self.overlay.layer_f.read();
            if layer_f
                .name_index
                .get(&parent)
                .is_some_and(|m| m.contains_key(name))
            {
                return true;
            }
        }
        let parent_for_layer_m = self.resolve_backend_parent(parent);
        let ino_opt = self.layer_m.read().lookup_ino(parent_for_layer_m, name);
        if let Some(ino) = ino_opt {
            return !self.overlay.layer_t.read().is_tombstoned(ino)
                && !self.overlay.layer_a.read().is_deleted(ino);
        }
        false
    }

    pub(crate) fn is_dir_empty(&self, ino: u64) -> bool {
        let is_layer_f = {
            let layer_f = self.overlay.layer_f.read();
            if layer_f
                .children
                .get(&ino)
                .is_some_and(|children| !children.is_empty())
            {
                return false;
            }
            layer_f.inodes.contains_key(&ino)
        };

        let backend_dir_ino = if is_layer_f {
            self.overlay
                .layer_d
                .read()
                .directory_redirects
                .get(&ino)
                .copied()
        } else {
            Some(ino)
        };

        if let Some(b_ino) = backend_dir_ino {
            let layer_m = self.layer_m.read();
            if let Some(children) = layer_m.children.get(&b_ino) {
                let layer_a = self.overlay.layer_a.read();
                let layer_t = self.overlay.layer_t.read();
                for &child_ino in children {
                    if !layer_a.is_deleted(child_ino) && !layer_t.is_tombstoned(child_ino) {
                        return false;
                    }
                }
            }
        }
        true
    }

    pub(crate) fn is_descendant(&self, ancestor_ino: u64, mut node_ino: u64) -> bool {
        let mut visited = rustc_hash::FxHashSet::default();
        let layer_f = self.overlay.layer_f.read();
        let layer_m = self.layer_m.read();
        while node_ino != crate::layers::layer_m::ROOT_INODE {
            if node_ino == ancestor_ino {
                return true;
            }
            if !visited.insert(node_ino) {
                break;
            }
            if let Some(meta) = layer_f.inodes.get(&node_ino) {
                node_ino = meta.parent;
            } else if let Some(meta) = layer_m.get_metadata(node_ino) {
                node_ino = meta.parent;
            } else {
                break;
            }
        }
        node_ino == ancestor_ino
    }

    pub(crate) fn cleanup_removed_layer_f_ino(&self, ino: u64) -> std::io::Result<Option<u64>> {
        let mut actions = Vec::new();
        {
            let mut layer_f = self.overlay.layer_f.write();
            layer_f.symlink_targets.remove(&ino);
            if let Some(mut exts) = layer_f.file_extents.remove(&ino) {
                actions.extend(exts.truncate_past(0));
            }
        }
        let redirect_old = {
            let mut layer_d = self.overlay.layer_d.write();
            layer_d.dependencies.remove(&ino);
            layer_d.directory_redirects.remove(&ino)
        };
        self.overlay.layer_s.write().overrides.remove(&ino);
        self.apply_ref_actions(actions)?;
        if self.overlay.wal.read().is_some() {
            use crate::layers::wal::WalOp;
            self.overlay.log_wal(&[
                WalOp::PutLayerFExtents { ino, extents: None },
                WalOp::PutLayerFSymlink { ino, target: None },
                WalOp::PutLayerDDep {
                    layer_f_ino: ino,
                    extents: None,
                },
                WalOp::PutLayerDRedirect {
                    layer_f_ino: ino,
                    old_rel_path: None,
                },
            ])?;
        }
        Ok(redirect_old)
    }

    pub(crate) fn cleanup_deleted_backend_ino(&self, ino: u64) -> std::io::Result<()> {
        let actions = {
            let mut layer_d = self.overlay.layer_d.write();
            layer_d
                .modified_extents
                .remove(&ino)
                .map(|mut exts| exts.truncate_past(0))
                .unwrap_or_default()
        };
        self.overlay.layer_s.write().overrides.remove(&ino);
        self.apply_ref_actions(actions)?;
        if self.overlay.wal.read().is_some() {
            use crate::layers::wal::{backend_rel_path, WalOp};
            let rel_opt = backend_rel_path(ino, &self.layer_m.read());
            if let Some(rel_path) = rel_opt {
                self.overlay.log_wal(&[
                    WalOp::PutLayerDModified {
                        rel_path: rel_path.clone(),
                        extents: None,
                    },
                    WalOp::PutLayerSOverride {
                        rel_path,
                        stat: None,
                    },
                ])?;
            }
        }
        Ok(())
    }

    pub(crate) fn get_merged_backend_attr(&self, ino: u64) -> Option<fuser::FileAttr> {
        let meta = {
            let layer_m = self.layer_m.read();
            layer_m.get_metadata(ino).cloned()
        };

        if let Some(meta) = meta {
            let mut final_size = meta.size;
            let mut final_mtime = meta.mtime;
            let mut final_ctime = meta.ctime;
            let mut final_atime = meta.atime;
            let mut final_mode = (meta.mode & 0o7777) as u16;
            let mut final_uid = meta.uid;
            let mut final_gid = meta.gid;

            {
                let layer_s = self.overlay.layer_s.read();
                if let Some(override_stat) = layer_s.overrides.get(&ino) {
                    if let Some(s) = override_stat.size {
                        final_size = s;
                    }
                    if let Some(m) = override_stat.mtime {
                        final_mtime = m;
                    }
                    if let Some(c) = override_stat.ctime {
                        final_ctime = c;
                    }
                    if let Some(a) = override_stat.atime {
                        final_atime = a;
                    }
                    if let Some(m) = override_stat.mode {
                        final_mode = m as u16;
                    }
                    if let Some(u) = override_stat.uid {
                        final_uid = u;
                    }
                    if let Some(g) = override_stat.gid {
                        final_gid = g;
                    }
                }
            }

            Some(create_file_attr(
                ino,
                final_size,
                meta.kind,
                final_mtime,
                final_ctime,
                final_atime,
                final_mode,
                final_uid,
                final_gid,
            ))
        } else {
            None
        }
    }
}

impl Filesystem for MantleFS {
    fn lookup(&mut self, req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::lookup::lookup(self, req, parent, name, reply);
    }

    fn getattr(&mut self, req: &Request, ino: u64, reply: ReplyAttr) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::getattr::getattr(self, req, ino, reply);
    }

    fn readdir(&mut self, req: &Request, ino: u64, fh: u64, offset: i64, reply: ReplyDirectory) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::readdir::readdir(self, req, ino, fh, offset, reply);
    }

    fn mkdir(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::mkdir::mkdir(self, req, parent, name, mode, umask, reply);
    }

    fn create(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: fuser::ReplyCreate,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::create::create(self, req, parent, name, mode, umask, flags, reply);
    }

    fn unlink(&mut self, req: &Request, parent: u64, name: &OsStr, reply: fuser::ReplyEmpty) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::unlink::unlink(self, req, parent, name, reply);
    }

    fn rmdir(&mut self, req: &Request, parent: u64, name: &OsStr, reply: fuser::ReplyEmpty) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::rmdir::rmdir(self, req, parent, name, reply);
    }

    fn read(
        &mut self,
        req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        size: u32,
        flags: i32,
        lock_owner: Option<u64>,
        reply: fuser::ReplyData,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::read::read(self, req, ino, fh, offset, size, flags, lock_owner, reply);
    }

    fn write(
        &mut self,
        req: &Request,
        ino: u64,
        fh: u64,
        offset: i64,
        data: &[u8],
        write_flags: u32,
        flags: i32,
        lock_owner: Option<u64>,
        reply: fuser::ReplyWrite,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::write::write(
            self,
            req,
            ino,
            fh,
            offset,
            data,
            write_flags,
            flags,
            lock_owner,
            reply,
        );
    }

    fn setattr(
        &mut self,
        req: &Request,
        ino: u64,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<fuser::TimeOrNow>,
        mtime: Option<fuser::TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<u64>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<u32>,
        reply: ReplyAttr,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::setattr::setattr(
            self, req, ino, mode, uid, gid, size, atime, mtime, ctime, fh, crtime, chgtime,
            bkuptime, flags, reply,
        );
    }

    fn rename(
        &mut self,
        req: &Request,
        parent: u64,
        name: &OsStr,
        newparent: u64,
        newname: &OsStr,
        flags: u32,
        reply: fuser::ReplyEmpty,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::rename::rename(self, req, parent, name, newparent, newname, flags, reply);
    }

    fn copy_file_range(
        &mut self,
        req: &Request,
        ino_in: u64,
        fh_in: u64,
        offset_in: i64,
        ino_out: u64,
        fh_out: u64,
        offset_out: i64,
        len: u64,
        flags: u32,
        reply: fuser::ReplyWrite,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::copy_file_range::copy_file_range(
            self, req, ino_in, fh_in, offset_in, ino_out, fh_out, offset_out, len, flags, reply,
        );
    }

    fn fsync(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        match self.overlay.sync_wal() {
            Ok(()) => reply.ok(),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn fsyncdir(
        &mut self,
        _req: &Request,
        _ino: u64,
        _fh: u64,
        _datasync: bool,
        reply: fuser::ReplyEmpty,
    ) {
        match self.overlay.sync_wal() {
            Ok(()) => reply.ok(),
            Err(_) => reply.error(libc::EIO),
        }
    }

    fn readlink(&mut self, req: &Request, ino: u64, reply: fuser::ReplyData) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::readlink::readlink(self, req, ino, reply);
    }

    fn symlink(
        &mut self,
        req: &Request,
        parent: u64,
        link_name: &OsStr,
        target: &std::path::Path,
        reply: ReplyEntry,
    ) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::symlink::symlink(self, req, parent, link_name, target, reply);
    }

    fn statfs(&mut self, req: &Request, ino: u64, reply: fuser::ReplyStatfs) {
        let lock = self.global_lock.clone();
        let _guard = lock.read();
        ops::statfs::statfs(self, req, ino, reply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layers::extent::{Extent, ExtentList};
    use crate::layers::layer_f::NewInodeMeta;
    use crate::layers::layer_m::ROOT_INODE;
    use std::fs;
    use std::path::PathBuf;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mantle_fs_{}_{}_{}",
            label,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_is_dir_empty_checks_redirected_backend_children() {
        let dir = temp_dir("dir_empty");
        fs::create_dir_all(dir.join("old_dir")).unwrap();
        fs::write(dir.join("old_dir").join("child.txt"), b"data").unwrap();

        let layer_m = Arc::new(RwLock::new(LayerM::new(&dir).unwrap()));
        let overlay = Arc::new(MantleOverlay::new().unwrap());
        let fs = MantleFS::new(layer_m.clone(), overlay.clone(), Arc::new(RwLock::new(())));

        let (dir_ino, child_ino) = {
            let lm = layer_m.read();
            let d = lm.lookup_ino(ROOT_INODE, OsStr::new("old_dir")).unwrap();
            (d, lm.lookup_ino(d, OsStr::new("child.txt")).unwrap())
        };

        let now = SystemTime::now();
        overlay.layer_t.write().tombstone(dir_ino);
        overlay.layer_f.write().inodes.insert(
            dir_ino,
            NewInodeMeta {
                name: "moved_dir".into(),
                parent: ROOT_INODE,
                kind: FileType::Directory,
                size: 4096,
                mtime: now,
                ctime: now,
                atime: now,
                mode: 0o755,
                uid: 1000,
                gid: 1000,
            },
        );
        overlay.layer_f.write().add_child(ROOT_INODE, dir_ino, "moved_dir".into());
        overlay.layer_d.write().add_redirect(dir_ino, dir_ino);

        assert!(!fs.is_dir_empty(dir_ino));
        overlay.layer_a.write().mark_deleted(child_ino);
        assert!(fs.is_dir_empty(dir_ino));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_is_descendant_and_cleanup_helpers() {
        let dir = temp_dir("cleanup");
        fs::create_dir_all(dir.join("p").join("c")).unwrap();
        fs::write(dir.join("f.txt"), b"abc").unwrap();

        let layer_m = Arc::new(RwLock::new(LayerM::new(&dir).unwrap()));
        let overlay = Arc::new(MantleOverlay::new().unwrap());
        let fs = MantleFS::new(layer_m.clone(), overlay.clone(), Arc::new(RwLock::new(())));

        let (p_ino, c_ino, f_ino) = {
            let lm = layer_m.read();
            let p = lm.lookup_ino(ROOT_INODE, OsStr::new("p")).unwrap();
            let c = lm.lookup_ino(p, OsStr::new("c")).unwrap();
            let f = lm.lookup_ino(ROOT_INODE, OsStr::new("f.txt")).unwrap();
            (p, c, f)
        };
        assert!(fs.is_descendant(p_ino, c_ino));
        assert!(!fs.is_descendant(c_ino, p_ino));

        // Cleanup backend modified extents & LayerC refcounts
        let cid = overlay.layer_c.write().write_block(b"patch").unwrap();
        overlay.layer_d.write().modified_extents.insert(
            f_ino,
            ExtentList {
                extents: vec![Extent::LayerC {
                    file_offset: 0,
                    cache_id: cid,
                    offset: 0,
                    length: 5,
                }],
            },
        );
        fs.cleanup_deleted_backend_ino(f_ino).unwrap();
        assert!(!overlay.layer_d.read().modified_extents.contains_key(&f_ino));
        assert!(!overlay.layer_c.read().blocks.contains_key(&cid));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_commit_new_layer_f_entry_rolls_back_on_wal_error() {
        let backend = temp_dir("rollback_backend");
        let state_dir = temp_dir("rollback_state");

        let layer_m = Arc::new(RwLock::new(LayerM::new(&backend).unwrap()));
        let overlay = Arc::new(
            MantleOverlay::with_nvme_state(state_dir.clone(), &layer_m.read(), false).unwrap(),
        );
        overlay
            .wal
            .write()
            .as_mut()
            .unwrap()
            .reopen_readonly_for_test()
            .unwrap();
        let fs = MantleFS::new(layer_m, overlay.clone(), Arc::new(RwLock::new(())));

        let ino = {
            let mut lf = overlay.layer_f.write();
            let ino = lf.allocate_inode();
            let now = SystemTime::now();
            lf.inodes.insert(
                ino,
                NewInodeMeta {
                    name: "bad_link".into(),
                    parent: ROOT_INODE,
                    kind: FileType::Symlink,
                    size: 6,
                    mtime: now,
                    ctime: now,
                    atime: now,
                    mode: 0o777,
                    uid: 1000,
                    gid: 1000,
                },
            );
            lf.symlink_targets.insert(ino, PathBuf::from("target"));
            lf.add_child(ROOT_INODE, ino, "bad_link".into());
            ino
        };

        let res = fs.commit_new_layer_f_entry(
            ROOT_INODE,
            ino,
            OsStr::new("bad_link"),
            vec![crate::layers::wal::WalOp::PutLayerFSymlink {
                ino,
                target: Some(PathBuf::from("target")),
            }],
        );
        assert!(res.is_err());
        assert!(overlay.is_wal_degraded());
        let lf = overlay.layer_f.read();
        assert!(!lf.inodes.contains_key(&ino));
        assert!(!lf.symlink_targets.contains_key(&ino));
        assert!(lf.name_index.get(&ROOT_INODE).is_none_or(|m| m.is_empty()));
        assert!(!overlay.layer_s.read().overrides.contains_key(&ROOT_INODE));

        let _ = fs::remove_dir_all(&backend);
        let _ = fs::remove_dir_all(&state_dir);
    }
}
