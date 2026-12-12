use super::super::{create_file_attr, STAGING_DIR_NAME, TTL};
use crate::fuse::MantleFS;
use fuser::{FileType, ReplyEntry, Request};
use std::ffi::OsStr;
use std::path::Path;
use std::time::SystemTime;

pub fn symlink(
    fs: &mut MantleFS,
    req: &Request,
    parent: u64,
    link_name: &OsStr,
    target: &Path,
    reply: ReplyEntry,
) {
    if link_name == OsStr::new(STAGING_DIR_NAME) {
        reply.error(libc::EACCES);
        return;
    }
    if fs.overlay.is_wal_degraded() {
        reply.error(libc::EIO);
        return;
    }
    if fs.entry_exists(parent, link_name) {
        reply.error(libc::EEXIST);
        return;
    }

    let target_len = target.as_os_str().as_encoded_bytes().len() as u64;
    let now = SystemTime::now();
    let ino = {
        let mut layer_f = fs.overlay.layer_f.write();
        let ino = layer_f.allocate_inode();
        let meta = crate::layers::layer_f::NewInodeMeta {
            name: link_name.to_os_string(),
            parent,
            kind: FileType::Symlink,
            size: target_len,
            mtime: now,
            ctime: now,
            atime: now,
            mode: 0o777,
            uid: req.uid(),
            gid: req.gid(),
        };
        layer_f.inodes.insert(ino, meta);
        layer_f.symlink_targets.insert(ino, target.to_path_buf());
        layer_f.add_child(parent, ino, link_name.to_os_string());
        ino
    };

    let extra = vec![crate::layers::wal::WalOp::PutLayerFSymlink {
        ino,
        target: Some(target.to_path_buf()),
    }];
    if fs
        .commit_new_layer_f_entry(parent, ino, link_name, extra)
        .is_err()
    {
        reply.error(libc::EIO);
        return;
    }

    let attr = create_file_attr(
        ino,
        target_len,
        FileType::Symlink,
        now,
        now,
        now,
        0o777,
        req.uid(),
        req.gid(),
    );
    reply.entry(&TTL, &attr, 0);
}
