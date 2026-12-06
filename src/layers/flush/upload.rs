use super::fs_ops::copy_file_range_with_cow;
use crate::layers::{Extent, LayerC};
use log::error;
use rustc_hash::FxHashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

pub(super) struct LayerCWrite {
    pub target_path: PathBuf,
    pub file_offset: u64,
    pub cache_id: u64,
    pub cache_offset: u64,
    pub length: u64,
}

pub(super) fn collect_layer_c_writes(
    extents: &[Extent],
    target_path: &Path,
    out: &mut Vec<LayerCWrite>,
) {
    for ext in extents {
        if let Extent::LayerC {
            file_offset,
            cache_id,
            offset,
            length,
        } = ext
        {
            out.push(LayerCWrite {
                target_path: target_path.to_path_buf(),
                file_offset: *file_offset,
                cache_id: *cache_id,
                cache_offset: *offset,
                length: *length,
            });
        }
    }
}

pub(super) fn upload_layer_c_writes(
    writes: &mut [LayerCWrite],
    staging_dir: &Path,
    layer_c: &LayerC,
    is_cow: bool,
) -> bool {
    if writes.is_empty() {
        return true;
    }

    writes.sort_by(|a, b| {
        a.target_path
            .cmp(&b.target_path)
            .then_with(|| a.file_offset.cmp(&b.file_offset))
    });

    let mut ok = true;

    if is_cow {
        let hdd_stage_path = staging_dir.join("layer_c_stage.bin");
        let mut hdd_offsets: FxHashMap<u64, u64> = FxHashMap::default();
        let mut cursor = 0u64;

        let stage_res = (|| -> io::Result<File> {
            let mut hdd_stage = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&hdd_stage_path)?;

            for w in writes.iter() {
                if hdd_offsets.contains_key(&w.cache_id) {
                    continue;
                }
                let len = layer_c
                    .blocks
                    .get(&w.cache_id)
                    .map(|m| m.length as usize)
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing LayerC block"))?;
                let data = layer_c
                    .read_block(w.cache_id, 0, len)?
                    .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "missing LayerC block"))?;
                hdd_stage.write_all(&data)?;
                hdd_offsets.insert(w.cache_id, cursor);
                cursor += data.len() as u64;
            }
            hdd_stage.sync_all()?;
            Ok(hdd_stage)
        })();

        let hdd_stage = match stage_res {
            Ok(f) => f,
            Err(e) => {
                error!("Failed to upload LayerC staging file to CoW backend: {}", e);
                return false;
            }
        };

        let mut idx = 0;
        while idx < writes.len() {
            let path = &writes[idx].target_path;
            let end = writes[idx..]
                .iter()
                .position(|w| &w.target_path != path)
                .map_or(writes.len(), |pos| idx + pos);

            match OpenOptions::new().write(true).open(path) {
                Ok(mut out_file) => {
                    let group = &writes[idx..end];
                    let mut g = 0;
                    while g < group.len() {
                        let Some(&base_off) = hdd_offsets.get(&group[g].cache_id) else {
                            ok = false;
                            g += 1;
                            continue;
                        };
                        let src_start = base_off + group[g].cache_offset;
                        let dst_start = group[g].file_offset;
                        let mut span_len = group[g].length;
                        g += 1;

                        while g < group.len() {
                            let Some(&next_base) = hdd_offsets.get(&group[g].cache_id) else {
                                break;
                            };
                            let next_src = next_base + group[g].cache_offset;
                            if next_src == src_start + span_len
                                && group[g].file_offset == dst_start + span_len
                            {
                                span_len += group[g].length;
                                g += 1;
                            } else {
                                break;
                            }
                        }

                        if let Err(e) = copy_file_range_with_cow(
                            &hdd_stage,
                            src_start,
                            &mut out_file,
                            dst_start,
                            span_len,
                            true,
                        ) {
                            error!("Failed to clone/copy LayerC extent to {:?}: {}", path, e);
                            ok = false;
                        }
                    }
                    if let Err(e) = out_file.sync_all() {
                        error!("Failed to sync target file {:?}: {}", path, e);
                        ok = false;
                    }
                }
                Err(e) => {
                    error!("Failed to open {:?} for LayerC CoW upload: {}", path, e);
                    ok = false;
                }
            }
            idx = end;
        }
        drop(hdd_stage);
        let _ = std::fs::remove_file(&hdd_stage_path);
    } else {
        let mut idx = 0;
        while idx < writes.len() {
            let path = &writes[idx].target_path;
            let end = writes[idx..]
                .iter()
                .position(|w| &w.target_path != path)
                .map_or(writes.len(), |pos| idx + pos);

            match OpenOptions::new().write(true).open(path) {
                Ok(out_file) => {
                    for w in &writes[idx..end] {
                        match layer_c.read_block(w.cache_id, w.cache_offset, w.length as usize) {
                            Ok(Some(data)) => {
                                if let Err(e) = out_file.write_all_at(&data, w.file_offset) {
                                    error!("Failed to write LayerC chunk to {:?}: {}", path, e);
                                    ok = false;
                                }
                            }
                            Ok(None) => {
                                error!("CRITICAL: Cache block {} missing during flush!", w.cache_id);
                                ok = false;
                            }
                            Err(e) => {
                                error!("Failed to read cache block {}: {}", w.cache_id, e);
                                ok = false;
                            }
                        }
                    }
                    if let Err(e) = out_file.sync_all() {
                        error!("Failed to sync target file {:?}: {}", path, e);
                        ok = false;
                    }
                }
                Err(e) => {
                    error!("Failed to open {:?} for LayerC upload: {}", path, e);
                    ok = false;
                }
            }
            idx = end;
        }
    }

    ok
}
