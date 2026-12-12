use crate::fuse::MantleFS;
use crate::layers::extent::{Extent, ExtentList, RefAction};
use fuser::{FileType, ReplyWrite, Request};
use std::time::SystemTime;

fn extract_overlapping(
    extents: &[Extent],
    src_start: u64,
    src_end: u64,
    dst_base: u64,
    out: &mut ExtentList,
) {
    for ext in extents {
        let ext_start = ext.file_offset();
        let ext_end = ext_start.saturating_add(ext.length());
        if ext_end <= src_start || ext_start >= src_end {
            continue;
        }
        let ov_start = ext_start.max(src_start);
        let ov_end = ext_end.min(src_end);
        let ov_len = ov_end - ov_start;
        if ov_len == 0 {
            continue;
        }
        let shift = ov_start - ext_start;
        let dst_off = dst_base + (ov_start - src_start);

        let sliced = match *ext {
            Extent::Backend { ino, offset, .. } => Extent::Backend {
                file_offset: dst_off,
                ino,
                offset: offset + shift,
                length: ov_len,
            },
            Extent::LayerC {
                cache_id, offset, ..
            } => Extent::LayerC {
                file_offset: dst_off,
                cache_id,
                offset: offset + shift,
                length: ov_len,
            },
        };
        let _ = out.overwrite(sliced);
    }
}

/// Handles `copy_file_range` by cloning `Extent::Backend` ranges and incrementing
/// `LayerC` block reference counts without copying file payloads through RAM/NVMe.
pub fn copy_file_range(
    fs: &mut MantleFS,
    _req: &Request,
    ino_in: u64,
    _fh_in: u64,
    offset_in: i64,
    ino_out: u64,
    _fh_out: u64,
    offset_out: i64,
    len: u64,
    flags: u32,
    reply: ReplyWrite,
) {
    if flags != 0 || offset_in < 0 || offset_out < 0 {
        reply.error(libc::EINVAL);
        return;
    }
    let offset_in = offset_in as u64;
    let offset_out = offset_out as u64;

    // 1. Validate source inode and resolve its size & min_valid_size
    let (src_is_layer_f, src_size, src_min_valid) = {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(meta) = layer_f.inodes.get(&ino_in) {
            if meta.kind != FileType::RegularFile {
                reply.error(libc::EINVAL);
                return;
            }
            (true, meta.size, None)
        } else {
            drop(layer_f);
            if fs.overlay.layer_t.read().is_tombstoned(ino_in)
                || fs.overlay.layer_a.read().is_deleted(ino_in)
            {
                reply.error(libc::ENOENT);
                return;
            }
            fs.ensure_stat_fetched(ino_in);
            let meta_info = fs
                .layer_m
                .read()
                .get_metadata(ino_in)
                .map(|m| (m.kind, m.size));
            let Some((kind, m_size)) = meta_info else {
                reply.error(libc::ENOENT);
                return;
            };
            if kind != FileType::RegularFile {
                reply.error(libc::EINVAL);
                return;
            }
            let ls = fs.overlay.layer_s.read();
            let ov = ls.overrides.get(&ino_in);
            let eff_size = ov.and_then(|s| s.size).unwrap_or(m_size);
            let min_valid = ov.and_then(|s| s.min_valid_size);
            (false, eff_size, min_valid)
        }
    };

    // 2. Validate destination inode and resolve its current size
    if fs.overlay.is_wal_degraded() {
        reply.error(libc::EIO);
        return;
    }
    let (dest_is_layer_f, dest_prev_size) = {
        let layer_f = fs.overlay.layer_f.read();
        if let Some(meta) = layer_f.inodes.get(&ino_out) {
            if meta.kind == FileType::Directory {
                reply.error(libc::EISDIR);
                return;
            }
            if meta.kind != FileType::RegularFile {
                reply.error(libc::EINVAL);
                return;
            }
            (true, meta.size)
        } else {
            drop(layer_f);
            if fs.overlay.layer_t.read().is_tombstoned(ino_out)
                || fs.overlay.layer_a.read().is_deleted(ino_out)
            {
                reply.error(libc::ENOENT);
                return;
            }
            fs.ensure_stat_fetched(ino_out);
            let meta_info = fs
                .layer_m
                .read()
                .get_metadata(ino_out)
                .map(|m| (m.kind, m.size));
            let Some((kind, m_size)) = meta_info else {
                reply.error(libc::ENOENT);
                return;
            };
            if kind == FileType::Directory {
                reply.error(libc::EISDIR);
                return;
            }
            if kind != FileType::RegularFile {
                reply.error(libc::EINVAL);
                return;
            }
            let eff_size = fs
                .overlay
                .layer_s
                .read()
                .overrides
                .get(&ino_out)
                .and_then(|s| s.size)
                .unwrap_or(m_size);
            (false, eff_size)
        }
    };

    let actual_len = len.min(src_size.saturating_sub(offset_in));
    if actual_len == 0 {
        reply.written(0);
        return;
    }
    let src_end = offset_in.saturating_add(actual_len);
    let dst_end = offset_out.saturating_add(actual_len);

    // 3. Snapshot source extents for [offset_in .. src_end) before mutating destination
    let mut cloned = ExtentList::new();
    if src_is_layer_f {
        let layer_d = fs.overlay.layer_d.read();
        if let Some(deps) = layer_d.dependencies.get(&ino_in) {
            extract_overlapping(&deps.extents, offset_in, src_end, offset_out, &mut cloned);
        }
        drop(layer_d);

        let layer_f = fs.overlay.layer_f.read();
        if let Some(exts) = layer_f.file_extents.get(&ino_in) {
            extract_overlapping(&exts.extents, offset_in, src_end, offset_out, &mut cloned);
        }
    } else {
        let base_end = src_min_valid.map_or(src_end, |m| src_end.min(m));
        if base_end > offset_in {
            let _ = cloned.overwrite(Extent::Backend {
                file_offset: offset_out,
                ino: ino_in,
                offset: offset_in,
                length: base_end - offset_in,
            });
        }
        let layer_d = fs.overlay.layer_d.read();
        if let Some(mods) = layer_d.modified_extents.get(&ino_in) {
            extract_overlapping(&mods.extents, offset_in, src_end, offset_out, &mut cloned);
        }
    }

    // Fill any sparse hole gaps in `cloned` that overlap existing bytes in `ino_out`
    // so copying a sparse hole over non-zero destination data zeroes those bytes.
    if offset_out < dest_prev_size {
        let check_end = dst_end.min(dest_prev_size);
        let mut cursor = offset_out;
        let mut hole_ranges = Vec::new();
        for ext in &cloned.extents {
            let s = ext.file_offset();
            if s >= check_end {
                break;
            }
            if s > cursor {
                hole_ranges.push((cursor, s - cursor));
            }
            cursor = cursor.max(s.saturating_add(ext.length()));
        }
        if cursor < check_end {
            hole_ranges.push((cursor, check_end - cursor));
        }

        if !hole_ranges.is_empty() {
            let mut layer_c = fs.overlay.layer_c.write();
            for (h_off, h_len) in hole_ranges {
                let zeros = vec![0u8; h_len as usize];
                match layer_c.write_block(&zeros) {
                    Ok(cid) => {
                        let _ = cloned.overwrite(Extent::LayerC {
                            file_offset: h_off,
                            cache_id: cid,
                            offset: 0,
                            length: h_len,
                        });
                    }
                    Err(e) => {
                        log::error!("copy_file_range: failed writing zero-fill block: {}", e);
                        reply.error(libc::EIO);
                        return;
                    }
                }
            }
        }
    }

    // Increment refcounts for every LayerC extent we are adding to `ino_out`
    {
        let mut layer_c = fs.overlay.layer_c.write();
        for ext in &cloned.extents {
            if let Extent::LayerC { cache_id, .. } = ext {
                layer_c.increment_ref(*cache_id);
            }
        }
    }

    // 4. Apply cloned extents to destination inode
    let now = SystemTime::now();
    let mut ref_actions: Vec<RefAction> = Vec::new();
    let mut new_cids: Vec<u64> = Vec::new();
    for ext in &cloned.extents {
        if let Extent::LayerC { cache_id, .. } = ext {
            new_cids.push(*cache_id);
        }
    }
    if dest_is_layer_f {
        let mut layer_f = fs.overlay.layer_f.write();
        if let Some(meta) = layer_f.inodes.get_mut(&ino_out) {
            meta.mtime = now;
            meta.ctime = now;
            if dst_end > meta.size {
                meta.size = dst_end;
            }
        }
        let exts = layer_f.file_extents.entry(ino_out).or_default();
        for ext in cloned.extents {
            ref_actions.extend(exts.overwrite(ext));
        }
    } else {
        {
            let mut layer_d = fs.overlay.layer_d.write();
            let exts = layer_d.modified_extents.entry(ino_out).or_default();
            for ext in cloned.extents {
                ref_actions.extend(exts.overwrite(ext));
            }
        }
        let mut layer_s = fs.overlay.layer_s.write();
        let ov = layer_s.overrides.entry(ino_out).or_default();
        if dst_end > dest_prev_size {
            ov.size = Some(dst_end);
        }
        ov.mtime = Some(now);
        ov.ctime = Some(now);
    }

    if fs.apply_ref_actions(ref_actions).is_err() {
        reply.error(libc::EIO);
        return;
    }
    if fs.overlay.wal.read().is_some() {
        let mut ops = Vec::new();
        for cid in new_cids {
            fs.wal_push_layer_c_block(cid, &mut ops);
        }
        if dest_is_layer_f {
            fs.wal_push_layer_f_inode(ino_out, &mut ops);
            fs.wal_push_layer_f_extents(ino_out, &mut ops);
        } else {
            fs.wal_push_layer_d_modified(ino_out, &mut ops);
            fs.wal_push_layer_s(ino_out, &mut ops);
        }
        if fs.overlay.log_wal(&ops).is_err() {
            reply.error(libc::EIO);
            return;
        }
    }
    reply.written(actual_len as u32);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_overlapping_shifts_and_slices_extents() {
        let src = vec![
            Extent::Backend {
                file_offset: 0,
                ino: 10,
                offset: 100,
                length: 10,
            },
            Extent::LayerC {
                file_offset: 10,
                cache_id: 7,
                offset: 0,
                length: 10,
            },
        ];
        let mut out = ExtentList::new();
        // Copy [5..15) into destination offset 20
        extract_overlapping(&src, 5, 15, 20, &mut out);

        assert_eq!(
            out.extents,
            vec![
                Extent::Backend {
                    file_offset: 20,
                    ino: 10,
                    offset: 105,
                    length: 5,
                },
                Extent::LayerC {
                    file_offset: 25,
                    cache_id: 7,
                    offset: 0,
                    length: 5,
                },
            ]
        );
    }
}
