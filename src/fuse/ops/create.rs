use super::super::{STAGING_DIR_NAME, TTL, create_file_attr};
use crate::fuse::MantleFS;
use fuser::{FileType, ReplyCreate, Request};
use std::ffi::OsStr;
use std::time::SystemTime;

pub fn create(
    fs: &mut MantleFS,
    req: &Request,
    parent: u64,
    name: &OsStr,
    mode: u32,
    umask: u32,
    _flags: i32,
    reply: ReplyCreate,
) {
    if name == OsStr::new(STAGING_DIR_NAME) {
        reply.error(libc::EACCES);
        return;
    }
    if fs.overlay.is_wal_degraded() {
        reply.error(libc::EIO);
        return;
    }
    if fs.entry_exists(parent, name) {
        reply.error(libc::EEXIST);
        return;
    }
    let mut layer_f = fs.overlay.layer_f.write();
    let ino = layer_f.allocate_inode();

    let now = SystemTime::now();
    let meta = crate::layers::layer_f::NewInodeMeta {
        name: name.to_os_string(),
        parent,
        kind: FileType::RegularFile,
        size: 0,
        mtime: now,
        ctime: now,
        atime: now,
        mode: (mode & !umask) & 0o7777,
        uid: req.uid(),
        gid: req.gid(),
    };

    layer_f.inodes.insert(ino, meta);
    layer_f.add_child(parent, ino, name.to_os_string());

    let attr = create_file_attr(ino, 0, FileType::RegularFile, now, now, now, ((mode & !umask) & 0o7777) as u16, req.uid(), req.gid());

    drop(layer_f); // Prevent deadlock with update_parent_times

    if fs.overlay.wal.read().is_some() {
        if let Some(p_ref) = fs.wal_node_ref(parent) {
            let mut ops = Vec::new();
            fs.wal_push_layer_f_inode(ino, &mut ops);
            ops.push(crate::layers::wal::WalOp::AddLayerFChild {
                parent: p_ref,
                name: name.to_os_string(),
                child: ino,
            });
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

    reply.created(&TTL, &attr, 0, 0, 0);
}
