use crate::fuse::MantleFS;
use fuser::{FileType, ReplyEmpty, Request};
use libc::ENOENT;
use std::ffi::OsStr;

pub fn rmdir(fs: &mut MantleFS, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEmpty) {
    if fs.overlay.is_wal_degraded() {
        reply.error(libc::EIO);
        return;
    }
    let mut target_ino = None;
    let mut is_layer_f = false;

    // Search Layer F
    {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(&child_ino) = layer_f.name_index.get(&parent).and_then(|m| m.get(name)) {
            if let Some(meta) = layer_f.inodes.get(&child_ino) {
                if meta.kind != FileType::Directory {
                    reply.error(libc::ENOTDIR);
                    return;
                }
                target_ino = Some(child_ino);
                is_layer_f = true;
            }
        }
    }

    // Search Layer M
    if target_ino.is_none() {
        let parent_for_layer_m = fs.resolve_backend_parent(parent);
        let layer_m = fs.layer_m.read();
        if let Some(ino) = layer_m.lookup_ino(parent_for_layer_m, name) {
            if !fs.overlay.layer_t.read().is_tombstoned(ino)
                && !fs.overlay.layer_a.read().is_deleted(ino)
            {
                if let Some(meta) = layer_m.get_metadata(ino) {
                    if meta.kind != FileType::Directory {
                        reply.error(libc::ENOTDIR);
                        return;
                    }
                    target_ino = Some(ino);
                }
            }
        }
    }

    if let Some(ino) = target_ino {
        if !fs.is_dir_empty(ino) {
            reply.error(libc::ENOTEMPTY);
            return;
        }

        if is_layer_f {
            {
                let mut layer_f = fs.overlay.layer_f.write();
                layer_f.remove_child(parent, ino, name);
                layer_f.inodes.remove(&ino);
            }
            if fs.overlay.wal.read().is_some() {
                if let Some(p_ref) = fs.wal_node_ref(parent) {
                    use crate::layers::wal::WalOp;
                    if fs
                        .overlay
                        .log_wal(&[
                            WalOp::RemoveLayerFChild {
                                parent: p_ref,
                                name: name.to_os_string(),
                                child: ino,
                            },
                            WalOp::PutLayerFInode { ino, meta: None },
                        ])
                        .is_err()
                    {
                        reply.error(libc::EIO);
                        return;
                    }
                }
            }
            let removed = match fs.cleanup_removed_layer_f_ino(ino) {
                Ok(v) => v,
                Err(_) => {
                    reply.error(libc::EIO);
                    return;
                }
            };
            if let Some(old_backend_dir) = removed {
                fs.overlay.layer_a.write().mark_deleted(old_backend_dir);
                if fs.overlay.wal.read().is_some() {
                    if let Some(rel_path) =
                        crate::layers::wal::backend_rel_path(old_backend_dir, &fs.layer_m.read())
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
            fs.overlay.layer_a.write().mark_deleted(ino);
            if fs.overlay.wal.read().is_some() {
                if let Some(rel_path) =
                    crate::layers::wal::backend_rel_path(ino, &fs.layer_m.read())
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
            if fs.cleanup_deleted_backend_ino(ino).is_err() {
                reply.error(libc::EIO);
                return;
            }
        }

        if fs.update_parent_times(parent).is_err() {
            reply.error(libc::EIO);
            return;
        }
        reply.ok();
    } else {
        reply.error(ENOENT);
    }
}
