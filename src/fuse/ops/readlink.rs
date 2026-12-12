use crate::fuse::MantleFS;
use fuser::{FileType, ReplyData, Request};
use std::path::PathBuf;

pub fn readlink(fs: &mut MantleFS, _req: &Request, ino: u64, reply: ReplyData) {
    let mut overlay_target: Option<PathBuf> = None;
    let mut in_layer_f = false;

    {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(meta) = layer_f.inodes.get(&ino) {
            if meta.kind != FileType::Symlink {
                reply.error(libc::EINVAL);
                return;
            }
            overlay_target = layer_f.symlink_targets.get(&ino).cloned();
            in_layer_f = true;
        }
    }

    if let Some(target) = overlay_target {
        reply.data(target.as_os_str().as_encoded_bytes());
        return;
    }

    if !in_layer_f {
        if fs.overlay.layer_t.read().is_tombstoned(ino)
            || fs.overlay.layer_a.read().is_deleted(ino)
        {
            reply.error(libc::ENOENT);
            return;
        }
        let layer_m = fs.layer_m.read();
        match layer_m.get_metadata(ino) {
            Some(meta) if meta.kind != FileType::Symlink => {
                reply.error(libc::EINVAL);
                return;
            }
            None => {
                reply.error(libc::ENOENT);
                return;
            }
            _ => {}
        }
    }

    let orig_path = fs.layer_m.read().get_full_path(ino);
    match std::fs::read_link(&orig_path) {
        Ok(target) => reply.data(target.as_os_str().as_encoded_bytes()),
        Err(e) => reply.error(e.raw_os_error().unwrap_or(libc::EIO)),
    }
}
