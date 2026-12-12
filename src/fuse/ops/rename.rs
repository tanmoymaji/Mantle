use super::super::STAGING_DIR_NAME;
use crate::fuse::MantleFS;
use fuser::{FileType, ReplyEmpty, Request};
use libc::{EACCES, EEXIST, EINVAL, EISDIR, ENOENT, ENOTDIR, ENOTEMPTY};
use std::ffi::OsStr;
use std::time::SystemTime;

pub fn rename(
    fs: &mut MantleFS,
    _req: &Request,
    parent: u64,
    name: &OsStr,
    newparent: u64,
    newname: &OsStr,
    flags: u32,
    reply: ReplyEmpty,
) {
    // Reject unsupported flags (we only support RENAME_NOREPLACE which is 1)
    if (flags & !1) != 0 {
        reply.error(EINVAL);
        return;
    }
    if newname == OsStr::new(STAGING_DIR_NAME) {
        reply.error(EACCES);
        return;
    }
    if fs.overlay.is_wal_degraded() {
        reply.error(libc::EIO);
        return;
    }

    let mut source_ino = None;
    let mut is_layer_f = false;
    let mut src_kind = FileType::RegularFile;

    {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(&child_ino) = layer_f.name_index.get(&parent).and_then(|m| m.get(name)) {
            if let Some(meta) = layer_f.inodes.get(&child_ino) {
                source_ino = Some(child_ino);
                is_layer_f = true;
                src_kind = meta.kind;
            }
        }
    }

    if source_ino.is_none() {
        let parent_for_layer_m = fs.resolve_backend_parent(parent);

        let layer_m = fs.layer_m.read();
        if let Some(ino) = layer_m.lookup_ino(parent_for_layer_m, name) {
            if !fs.overlay.layer_t.read().is_tombstoned(ino)
                && !fs.overlay.layer_a.read().is_deleted(ino)
            {
                if let Some(meta) = layer_m.get_metadata(ino) {
                    source_ino = Some(ino);
                    src_kind = meta.kind;
                }
            }
        }
    }

    let Some(ino) = source_ino else {
        reply.error(ENOENT);
        return;
    };

    if src_kind == FileType::Directory && fs.is_descendant(ino, newparent) {
        reply.error(EINVAL);
        return;
    }

    // Check target existence & validate before modifying anything
    let mut dest_ino = None;
    let mut dest_is_layer_f = false;
    let mut dest_kind = FileType::RegularFile;

    {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(&child_ino) = layer_f
            .name_index
            .get(&newparent)
            .and_then(|m| m.get(newname))
        {
            if let Some(meta) = layer_f.inodes.get(&child_ino) {
                dest_ino = Some(child_ino);
                dest_is_layer_f = true;
                dest_kind = meta.kind;
            }
        }
    }

    if dest_ino.is_none() {
        let newparent_for_layer_m = fs.resolve_backend_parent(newparent);

        let layer_m = fs.layer_m.read();
        if let Some(d_ino) = layer_m.lookup_ino(newparent_for_layer_m, newname) {
            if !fs.overlay.layer_t.read().is_tombstoned(d_ino)
                && !fs.overlay.layer_a.read().is_deleted(d_ino)
            {
                if let Some(meta) = layer_m.get_metadata(d_ino) {
                    dest_ino = Some(d_ino);
                    dest_kind = meta.kind;
                }
            }
        }
    }

    if let Some(d_ino) = dest_ino {
        // RENAME_NOREPLACE is flag 1
        if (flags & 1) != 0 {
            reply.error(EEXIST);
            return;
        }
        if d_ino == ino {
            reply.ok();
            return;
        }
        if src_kind == FileType::Directory && dest_kind != FileType::Directory {
            reply.error(ENOTDIR);
            return;
        }
        if src_kind != FileType::Directory && dest_kind == FileType::Directory {
            reply.error(EISDIR);
            return;
        }
        if dest_kind == FileType::Directory && !fs.is_dir_empty(d_ino) {
            reply.error(ENOTEMPTY);
            return;
        }

        if dest_is_layer_f {
            {
                let mut layer_f = fs.overlay.layer_f.write();
                layer_f.remove_child(newparent, d_ino, newname);
                layer_f.inodes.remove(&d_ino);
            }
            if fs.overlay.wal.read().is_some() {
                if let Some(np_ref) = fs.wal_node_ref(newparent) {
                    use crate::layers::wal::WalOp;
                    if fs
                        .overlay
                        .log_wal(&[
                            WalOp::RemoveLayerFChild {
                                parent: np_ref,
                                name: newname.to_os_string(),
                                child: d_ino,
                            },
                            WalOp::PutLayerFInode {
                                ino: d_ino,
                                meta: None,
                            },
                        ])
                        .is_err()
                    {
                        reply.error(libc::EIO);
                        return;
                    }
                }
            }
            let old_dir = match fs.cleanup_removed_layer_f_ino(d_ino) {
                Ok(v) => v,
                Err(_) => {
                    reply.error(libc::EIO);
                    return;
                }
            };
            if let Some(old_dir_ino) = old_dir {
                fs.overlay.layer_a.write().mark_deleted(old_dir_ino);
                if fs.overlay.wal.read().is_some() {
                    if let Some(rel_path) =
                        crate::layers::wal::backend_rel_path(old_dir_ino, &fs.layer_m.read())
                    {
                        if fs
                            .overlay
                            .log_wal(&[crate::layers::wal::WalOp::MarkDeleted { rel_path }])
                            .is_err()
                        {
                            reply.error(libc::EIO);
                            return;
                        }
                    }
                }
            }
        } else {
            fs.overlay.layer_a.write().mark_deleted(d_ino);
            if fs.overlay.wal.read().is_some() {
                if let Some(rel_path) =
                    crate::layers::wal::backend_rel_path(d_ino, &fs.layer_m.read())
                {
                    if fs
                        .overlay
                        .log_wal(&[crate::layers::wal::WalOp::MarkDeleted { rel_path }])
                        .is_err()
                    {
                        reply.error(libc::EIO);
                        return;
                    }
                }
            }
            if fs.cleanup_deleted_backend_ino(d_ino).is_err() {
                reply.error(libc::EIO);
                return;
            }
        }
    }

    // Perform the Move
    if is_layer_f {
        // Case 1: Layer F Move
        let mut layer_f = fs.overlay.layer_f.write();
        layer_f.remove_child(parent, ino, name);

        if let Some(meta) = layer_f.inodes.get_mut(&ino) {
            meta.name = newname.to_os_string();
            meta.parent = newparent;
        }

        layer_f.add_child(newparent, ino, newname.to_os_string());
        drop(layer_f);
        if fs.overlay.wal.read().is_some() {
            if let (Some(p_ref), Some(np_ref)) =
                (fs.wal_node_ref(parent), fs.wal_node_ref(newparent))
            {
                use crate::layers::wal::WalOp;
                let mut ops = vec![WalOp::RemoveLayerFChild {
                    parent: p_ref,
                    name: name.to_os_string(),
                    child: ino,
                }];
                fs.wal_push_layer_f_inode(ino, &mut ops);
                ops.push(WalOp::AddLayerFChild {
                    parent: np_ref,
                    name: newname.to_os_string(),
                    child: ino,
                });
                if fs.overlay.log_wal(&ops).is_err() {
                    reply.error(libc::EIO);
                    return;
                }
            }
        }
    } else {
        // Case 2: Layer M Move (Tombstone + New Layer F + Layer D Dependency)
        fs.overlay.layer_t.write().tombstone(ino);

        fs.ensure_stat_fetched(ino);

        let (size, dep_len, kind, old_mtime, old_atime, old_mode, old_uid, old_gid) = {
            let mut size = 0;
            let mut kind = FileType::RegularFile;
            let mut old_mtime = SystemTime::now();
            let mut old_atime = SystemTime::now();
            let mut old_mode = 0o644;
            let mut old_uid = 1000;
            let mut old_gid = 1000;

            {
                let layer_m = fs.layer_m.read();
                if let Some(meta) = layer_m.get_metadata(ino) {
                    size = meta.size;
                    kind = meta.kind;
                    old_mtime = meta.mtime;
                    old_atime = meta.atime;
                    old_mode = meta.mode;
                    old_uid = meta.uid;
                    old_gid = meta.gid;
                }
            }

            let mut min_valid_size = None;
            if let Some(override_stat) = fs.overlay.layer_s.write().overrides.remove(&ino) {
                if let Some(m) = override_stat.mtime {
                    old_mtime = m;
                }
                if let Some(a) = override_stat.atime {
                    old_atime = a;
                }
                if let Some(s) = override_stat.size {
                    size = s;
                }
                min_valid_size = override_stat.min_valid_size;
                if let Some(m) = override_stat.mode {
                    old_mode = m;
                }
                if let Some(u) = override_stat.uid {
                    old_uid = u;
                }
                if let Some(g) = override_stat.gid {
                    old_gid = g;
                }
            }

            let dep_len = min_valid_size.map_or(size, |m| m.min(size));
            (size, dep_len, kind, old_mtime, old_atime, old_mode, old_uid, old_gid)
        };

        let (new_ino, kind) = {
            let mut layer_f = fs.overlay.layer_f.write();
            // Preserve the original inode number to prevent kernel dcache invalidation errors
            let new_ino = ino;

            let now = SystemTime::now();
            let meta = crate::layers::layer_f::NewInodeMeta {
                name: newname.to_os_string(),
                parent: newparent,
                kind,
                size,
                mtime: old_mtime,
                ctime: now,
                atime: old_atime,
                mode: old_mode & 0o7777,
                uid: old_uid,
                gid: old_gid,
            };

            layer_f.inodes.insert(new_ino, meta);
            layer_f.add_child(newparent, new_ino, newname.to_os_string());
            (new_ino, kind)
        };

        if kind == FileType::Directory {
            fs.overlay.layer_d.write().add_redirect(new_ino, ino);
        } else if kind == FileType::Symlink {
            // Symlinks carry no file data extents; flush recreates the link target from LayerM.
        } else {
            use crate::layers::extent::{Extent, ExtentList};
            let mut layer_d = fs.overlay.layer_d.write();
            let deps = if dep_len > 0 {
                vec![Extent::Backend {
                    file_offset: 0,
                    ino,
                    offset: 0,
                    length: dep_len,
                }]
            } else {
                vec![]
            };
            layer_d.add_dependency(new_ino, ExtentList { extents: deps });

            // Transplant pending modifications so they aren't lost
            if let Some(modified) = layer_d.modified_extents.remove(&ino) {
                let mut layer_f = fs.overlay.layer_f.write();
                layer_f.file_extents.insert(new_ino, modified);
            }
        }
        if fs.overlay.wal.read().is_some() {
            use crate::layers::wal::{backend_rel_path, extents_to_wal, WalOp};
            let mut ops = Vec::new();
            if let Some(rel_path) = backend_rel_path(ino, &fs.layer_m.read()) {
                ops.push(WalOp::MarkTombstoned {
                    rel_path: rel_path.clone(),
                });
                ops.push(WalOp::PutLayerSOverride {
                    rel_path: rel_path.clone(),
                    stat: None,
                });
                if kind == FileType::Directory {
                    ops.push(WalOp::PutLayerDRedirect {
                        layer_f_ino: new_ino,
                        old_rel_path: Some(rel_path),
                    });
                } else if kind != FileType::Symlink {
                    ops.push(WalOp::PutLayerDModified {
                        rel_path,
                        extents: None,
                    });
                }
            }
            fs.wal_push_layer_f_inode(new_ino, &mut ops);
            if let Some(np_ref) = fs.wal_node_ref(newparent) {
                ops.push(WalOp::AddLayerFChild {
                    parent: np_ref,
                    name: newname.to_os_string(),
                    child: new_ino,
                });
            }
            if kind != FileType::Directory && kind != FileType::Symlink {
                let layer_m = fs.layer_m.read();
                let deps = fs
                    .overlay
                    .layer_d
                    .read()
                    .dependencies
                    .get(&new_ino)
                    .and_then(|list| extents_to_wal(&list.extents, &layer_m));
                ops.push(WalOp::PutLayerDDep {
                    layer_f_ino: new_ino,
                    extents: deps,
                });
                drop(layer_m);
                fs.wal_push_layer_f_extents(new_ino, &mut ops);
            }
            if fs.overlay.log_wal(&ops).is_err() {
                reply.error(libc::EIO);
                return;
            }
        }
    }

    if fs.update_parent_times(parent).is_err() {
        reply.error(libc::EIO);
        return;
    }
    if parent != newparent && fs.update_parent_times(newparent).is_err() {
        reply.error(libc::EIO);
        return;
    }

    reply.ok();
}
