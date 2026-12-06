use crate::layers::layer_f::LayerF;
use crate::layers::layer_m::ROOT_INODE;
use crate::layers::{Extent, LayerM};
use log::error;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const COPY_CHUNK_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB

/// Flushes all dirty file data, inodes, and directory entries on the filesystem
/// containing `path` from the Linux kernel buffer to the physical storage device.
pub(super) fn sync_step_barrier(path: &Path) -> io::Result<()> {
    let dir = File::open(path)?;
    if unsafe { libc::syncfs(dir.as_raw_fd()) } < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENOSYS) {
            dir.sync_all()?;
        } else {
            return Err(err);
        }
    }
    Ok(())
}

/// Detects if the backend filesystem supports Copy-on-Write (`FICLONE`),
/// using probe files strictly inside the isolated staging directory.
pub(super) fn supports_cow(staging_dir: &Path) -> bool {
    let test_a = staging_dir.join(".cow_probe_a");
    let test_b = staging_dir.join(".cow_probe_b");

    let supported = (|| -> io::Result<bool> {
        let mut a = File::create(&test_a)?;
        a.write_all(b"test")?;
        let b = File::create(&test_b)?;
        Ok(unsafe { libc::ioctl(b.as_raw_fd(), libc::FICLONE, a.as_raw_fd()) } == 0)
    })()
    .unwrap_or(false);

    let _ = std::fs::remove_file(&test_a);
    let _ = std::fs::remove_file(&test_b);
    supported
}

#[repr(C)]
struct FileCloneRange {
    src_fd: i64,
    src_offset: u64,
    src_length: u64,
    dest_offset: u64,
}

fn clone_file_range(
    src_fd: libc::c_int,
    src_offset: u64,
    dest_fd: libc::c_int,
    dest_offset: u64,
    length: u64,
) -> io::Result<()> {
    let range = FileCloneRange {
        src_fd: src_fd as i64,
        src_offset,
        src_length: length,
        dest_offset,
    };
    if unsafe { libc::ioctl(dest_fd, libc::FICLONERANGE, &range as *const _) } < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

pub(super) fn copy_file_range_with_cow(
    in_file: &File,
    src_off: u64,
    out_file: &mut File,
    dest_off: u64,
    length: u64,
    is_cow: bool,
) -> io::Result<()> {
    if length == 0 {
        return Ok(());
    }
    if is_cow
        && clone_file_range(
            in_file.as_raw_fd(),
            src_off,
            out_file.as_raw_fd(),
            dest_off,
            length,
        )
        .is_ok()
    {
        return Ok(());
    }

    out_file.seek(SeekFrom::Start(dest_off))?;
    let file_len = in_file.metadata()?.len();
    let actual_len = length.min(file_len.saturating_sub(src_off));
    let mut buffer = vec![0u8; actual_len.min(COPY_CHUNK_SIZE) as usize];
    let mut bytes_read = 0u64;

    while bytes_read < actual_len {
        let to_read = (actual_len - bytes_read).min(COPY_CHUNK_SIZE) as usize;
        in_file.read_exact_at(&mut buffer[..to_read], src_off + bytes_read)?;
        out_file.write_all(&buffer[..to_read])?;
        bytes_read += to_read as u64;
    }
    Ok(())
}

pub(super) fn copy_backend_extents(
    extents: &[Extent],
    out_file: &mut File,
    layer_m: &LayerM,
    is_cow: bool,
) -> bool {
    let mut ok = true;
    for ext in extents {
        if let Extent::Backend {
            ino: b_ino,
            offset: b_off,
            length,
            ..
        } = ext
        {
            let b_path = layer_m.get_full_path(*b_ino);
            let res = File::open(&b_path).and_then(|in_file| {
                copy_file_range_with_cow(&in_file, *b_off, out_file, ext.file_offset(), *length, is_cow)
            });
            if let Err(e) = res {
                error!("Failed to copy backend range from {:?}: {}", b_path, e);
                ok = false;
            }
        }
    }
    ok
}

/// Resolves the final post-flush path for any inode (whether in `LayerF`, `LayerM`,
/// or a `LayerF` entry nested inside a `LayerM` subdirectory of a moved folder).
pub(super) fn resolve_inode_path(
    source_dir: &str,
    ino: u64,
    layer_m: &LayerM,
    layer_f: &LayerF,
    reverse_redirects: &FxHashMap<u64, u64>,
) -> Option<PathBuf> {
    let mut components = Vec::new();
    let mut visited = FxHashSet::default();
    let mut curr = ino;

    while curr != ROOT_INODE {
        if !visited.insert(curr) {
            return None;
        }
        if let Some(meta) = layer_f.inodes.get(&curr) {
            components.push(meta.name.clone());
            curr = meta.parent;
        } else if let Some(&new_dir_ino) = reverse_redirects.get(&curr) {
            if new_dir_ino != curr {
                curr = new_dir_ino;
                continue;
            }
            let meta = layer_m.get_metadata(curr)?;
            components.push(meta.name.clone());
            curr = meta.parent;
        } else {
            let meta = layer_m.get_metadata(curr)?;
            components.push(meta.name.clone());
            curr = meta.parent;
        }
    }

    let mut path = PathBuf::from(source_dir);
    for c in components.into_iter().rev() {
        path.push(c);
    }
    Some(path)
}

fn to_timespec(t: Option<SystemTime>) -> libc::timespec {
    match t {
        Some(st) => match st.duration_since(UNIX_EPOCH) {
            Ok(d) => libc::timespec {
                tv_sec: d.as_secs() as libc::time_t,
                tv_nsec: d.subsec_nanos() as libc::c_long,
            },
            Err(_) => libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
        },
        None => libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
    }
}

pub(super) fn apply_file_times(
    path: &Path,
    atime: Option<SystemTime>,
    mtime: Option<SystemTime>,
) -> io::Result<()> {
    if atime.is_none() && mtime.is_none() {
        return Ok(());
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in path"))?;
    let times = [to_timespec(atime), to_timespec(mtime)];
    let ret = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct PendingMetadata {
    pub path: PathBuf,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub atime: Option<SystemTime>,
    pub mtime: Option<SystemTime>,
}

pub(super) fn apply_pending_metadata(meta: &PendingMetadata) -> io::Result<()> {
    let cur = std::fs::symlink_metadata(&meta.path)?;

    if meta.uid.is_some() || meta.gid.is_some() {
        let target_uid = meta.uid.unwrap_or_else(|| cur.uid());
        let target_gid = meta.gid.unwrap_or_else(|| cur.gid());
        if target_uid != cur.uid() || target_gid != cur.gid() {
            let c_path = CString::new(meta.path.as_os_str().as_bytes())
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL in path"))?;
            let uid_arg = if meta.uid.is_some() { target_uid } else { u32::MAX };
            let gid_arg = if meta.gid.is_some() { target_gid } else { u32::MAX };
            if unsafe { libc::lchown(c_path.as_ptr(), uid_arg, gid_arg) } < 0 {
                return Err(io::Error::last_os_error());
            }
        }
    }

    if !cur.file_type().is_symlink() {
        if let Some(mode) = meta.mode {
            std::fs::set_permissions(&meta.path, PermissionsExt::from_mode(mode & 0o7777))?;
        }
    }

    apply_file_times(&meta.path, meta.atime, meta.mtime)?;
    Ok(())
}

/// Pre-flight check before merging `src_dir` into an existing `dst_dir`.
pub(super) fn check_dir_merge_conflicts(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());

        match std::fs::symlink_metadata(&dst_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(dst_meta) => {
                if file_type.is_dir() && dst_meta.is_dir() {
                    check_dir_merge_conflicts(&src_path, &dst_path)?;
                } else {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("destination {:?} conflicts with redirected entry", dst_path),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

pub(super) fn move_remaining_dir_contents(src_dir: &Path, dst_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(dst_dir)?;
    for entry in std::fs::read_dir(src_dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst_dir.join(entry.file_name());

        if file_type.is_dir() {
            match std::fs::symlink_metadata(&dst_path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    std::fs::rename(&src_path, &dst_path)?;
                }
                Ok(dst_meta) if dst_meta.is_dir() => {
                    move_remaining_dir_contents(&src_path, &dst_path)?;
                    std::fs::remove_dir(&src_path)?;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("destination {:?} is not a directory", dst_path),
                    ));
                }
                Err(e) => return Err(e),
            }
        } else {
            std::fs::rename(&src_path, &dst_path)?;
        }
    }
    Ok(())
}
