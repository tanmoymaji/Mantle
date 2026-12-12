mod fs_ops;
mod manifest;
#[cfg(test)]
mod tests;
mod upload;

pub use self::manifest::resume_interrupted_flush;

use self::fs_ops::{
    copy_backend_extents, copy_file_range_with_cow, resolve_inode_path, supports_cow,
    sync_step_barrier, PendingMetadata,
};
use self::manifest::{
    execute_manifest, finalize_staging, resume_interrupted_flush_with, save_manifest, CommitManifest,
    ManifestOp, MANIFEST_FILE,
};
use self::upload::{collect_layer_c_writes, upload_layer_c_writes, LayerCWrite};
use crate::fuse::STAGING_DIR_NAME;
use crate::layers::layer_a::LayerA;
use crate::layers::layer_d::LayerD;
use crate::layers::layer_f::LayerF;
use crate::layers::layer_m::ROOT_INODE;
use crate::layers::layer_s::LayerS;
use crate::layers::layer_t::LayerT;
use crate::layers::{LayerC, LayerM, MantleOverlay};
use log::{error, info};
use parking_lot::RwLock;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub(super) const OWNED_MARKER: &str = ".mantle_staging_owned";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushOutcome {
    /// All changes committed to backend, overlay cleared, and LayerM rescanned.
    Committed,
    /// All changes committed to backend and overlay cleared, but LayerM::rescan() failed.
    CommittedRescanFailed,
    /// Flush failed; overlay/LayerM state was kept intact (manifest/staging preserved if Step 3 started).
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeOutcome {
    /// Interrupted manifest rolled forward, overlay cleared, and LayerM rescanned.
    Resumed,
    /// No interrupted flush manifest was present.
    NothingToResume,
    /// Interrupted manifest rolled forward and overlay cleared, but LayerM::rescan() failed.
    ResumedRescanFailed,
    /// Roll-forward resume failed; manifest and staging preserved.
    Failed,
}

fn clear_overlay_guards(
    layer_f: &mut LayerF,
    layer_d: &mut LayerD,
    layer_a: &mut LayerA,
    layer_t: &mut LayerT,
    layer_s: &mut LayerS,
    layer_c: &mut LayerC,
) {
    layer_f.inodes.clear();
    layer_f.children.clear();
    layer_f.name_index.clear();
    layer_f.file_extents.clear();
    layer_f.symlink_targets.clear();
    layer_d.modified_extents.clear();
    layer_d.dependencies.clear();
    layer_d.directory_redirects.clear();
    layer_a.deleted_inodes.clear();
    layer_t.tombstoned_inodes.clear();
    layer_s.overrides.clear();
    layer_c.clear();
    if let Err(e) = layer_c.sync() {
        error!("Failed to sync truncated LayerC stage file: {}", e);
    }
}

fn clear_overlay(overlay: &MantleOverlay) {
    let mut layer_f = overlay.layer_f.write();
    let mut layer_d = overlay.layer_d.write();
    let mut layer_a = overlay.layer_a.write();
    let mut layer_t = overlay.layer_t.write();
    let mut layer_s = overlay.layer_s.write();
    let mut layer_c = overlay.layer_c.write();
    clear_overlay_guards(
        &mut layer_f,
        &mut layer_d,
        &mut layer_a,
        &mut layer_t,
        &mut layer_s,
        &mut layer_c,
    );
}

/// Resumes an interrupted flush while Mantle is running, clearing the overlay
/// and rescanning `LayerM` once the manifest commits.
pub fn resume_flush_live(
    source_dir: &str,
    layer_m: &Arc<RwLock<LayerM>>,
    overlay: &Arc<MantleOverlay>,
    global_lock: &Arc<RwLock<()>>,
) -> ResumeOutcome {
    let _guard = global_lock.write();
    match resume_interrupted_flush_with(source_dir, || {
        // Clear & sync NVMe WAL + stage.bin after Step 3 commits and before
        // finalize_staging unlinks commit_manifest.json, matching flush_to_backend.
        overlay.clear_wal()?;
        clear_overlay(overlay);
        Ok(())
    }) {
        Ok(false) => ResumeOutcome::NothingToResume,
        Ok(true) => {
            if let Err(e) = layer_m.write().rescan() {
                error!("Resume committed, but LayerM::rescan() failed: {}", e);
                return ResumeOutcome::ResumedRescanFailed;
            }
            ResumeOutcome::Resumed
        }
        Err(e) => {
            error!("Live roll-forward resume failed: {}", e);
            ResumeOutcome::Failed
        }
    }
}

/// Executes a roll-forward-safe 4-step commit to synchronize pending overlay changes
/// down to `source_dir`:
/// 1. **Step 1 (`LayerF` Structure):** Stage `LayerF` file placeholders & symlinks in `.mantle_staging/layer_f`, then sync.
/// 2. **Step 2 (`LayerD` + `LayerC` Materialization):** Copy/clone backend extents and upload `LayerC` chunks into the staged files, then sync.
/// 3. **Step 3 (Manifest + Atomic Merge):** Persist `commit_manifest.json` (with inode IDs & backups), execute `execute_manifest`, then sync.
/// 4. **Step 4 (Finalize):** Remove `.mantle_staging` (backups + manifest), sync, clear overlay + `LayerC`, and rescan `LayerM`.
pub fn flush_to_backend(
    source_dir: &str,
    layer_m: &Arc<RwLock<LayerM>>,
    overlay: &Arc<MantleOverlay>,
    global_lock: &Arc<RwLock<()>>,
) -> FlushOutcome {
    let _guard = global_lock.write();
    if overlay.is_wal_degraded() {
        error!("Overlay WAL is degraded; refusing flush_to_backend until restarted or repaired.");
        return FlushOutcome::Failed;
    }
    info!("Starting 4-step roll-forward flush to backend: {}", source_dir);

    let source_path = Path::new(source_dir);
    let staging_dir = source_path.join(STAGING_DIR_NAME);
    let staging_layer_f_dir = staging_dir.join("layer_f");
    let staging_layer_d_dir = staging_dir.join("layer_d");
    let staging_redirects_dir = staging_dir.join("redirects");
    let staging_backup_dir = staging_dir.join("backup");
    let owned_marker = staging_dir.join(OWNED_MARKER);
    let manifest_path = staging_dir.join(MANIFEST_FILE);

    if std::fs::symlink_metadata(&staging_dir).is_ok() {
        if manifest_path.exists() {
            error!(
                "Interrupted flush manifest exists at {:?}; run resume_interrupted_flush before starting a new flush.",
                manifest_path
            );
            return FlushOutcome::Failed;
        }
        if !owned_marker.exists() {
            error!(
                "Pre-existing {:?} is not owned by Mantle; refusing to overwrite.",
                staging_dir
            );
            return FlushOutcome::Failed;
        }
        if let Err(e) = std::fs::remove_dir_all(&staging_dir) {
            error!("Failed to clean owned staging dir {:?}: {}", staging_dir, e);
            return FlushOutcome::Failed;
        }
    }
    if let Err(e) = std::fs::create_dir_all(&staging_layer_f_dir)
        .and_then(|()| std::fs::create_dir_all(&staging_layer_d_dir))
        .and_then(|()| File::create(&owned_marker).map(|_| ()))
    {
        error!("Failed to create staging dirs: {}", e);
        return FlushOutcome::Failed;
    }

    let is_cow = supports_cow(&staging_dir);

    let mut layer_f = overlay.layer_f.write();
    let mut layer_d = overlay.layer_d.write();
    let mut layer_a = overlay.layer_a.write();
    let mut layer_t = overlay.layer_t.write();
    let mut layer_s = overlay.layer_s.write();
    let mut layer_c = overlay.layer_c.write();
    let layer_m_read = layer_m.read();

    let mut has_errors = false;
    let mut layer_f_dirs: Vec<PendingMetadata> = Vec::new();
    let mut redirect_dir_metadata: Vec<PendingMetadata> = Vec::new();
    let mut staged_installs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut deferred_metadata: Vec<PendingMetadata> = Vec::new();
    let mut layer_c_writes: Vec<LayerCWrite> = Vec::new();

    let reverse_redirects: FxHashMap<u64, u64> = layer_d
        .directory_redirects
        .iter()
        .map(|(&new_ino, &old_ino)| (old_ino, new_ino))
        .collect();

    // =========================================================================
    // Step 1: Stage Layer F structural entries (+ fsync barrier)
    // =========================================================================
    let mut staged_layer_f_files: Vec<(u64, PathBuf, u64)> = Vec::new();
    for (&ino, meta) in layer_f.inodes.iter() {
        if ino == ROOT_INODE {
            continue;
        }
        let Some(target_path) =
            resolve_inode_path(source_dir, ino, &layer_m_read, &layer_f, &reverse_redirects)
        else {
            error!("Broken parent chain for inode {} in Layer F", ino);
            has_errors = true;
            continue;
        };

        let pending = PendingMetadata {
            path: target_path.clone(),
            mode: if meta.kind == fuser::FileType::Symlink {
                None
            } else {
                Some(meta.mode)
            },
            uid: Some(meta.uid),
            gid: Some(meta.gid),
            atime: Some(meta.atime),
            mtime: Some(meta.mtime),
        };

        if meta.kind == fuser::FileType::Directory {
            if layer_d.directory_redirects.contains_key(&ino) {
                redirect_dir_metadata.push(pending);
            } else {
                layer_f_dirs.push(pending);
            }
        } else if meta.kind == fuser::FileType::Symlink {
            let target_res = if let Some(link_target) = layer_f.symlink_targets.get(&ino) {
                Ok(link_target.clone())
            } else {
                std::fs::read_link(layer_m_read.get_full_path(ino))
            };
            let staging_path = staging_layer_f_dir.join(ino.to_string());
            match target_res
                .and_then(|link_target| std::os::unix::fs::symlink(&link_target, &staging_path))
            {
                Ok(()) => {
                    staged_installs.push((staging_path, target_path));
                    deferred_metadata.push(pending);
                }
                Err(e) => {
                    error!("Failed to stage symlink inode {}: {}", ino, e);
                    has_errors = true;
                }
            }
        } else {
            let staging_path = staging_layer_f_dir.join(ino.to_string());
            if let Err(e) = File::create(&staging_path).and_then(|f| f.sync_all()) {
                error!("Failed to create staging file {:?}: {}", staging_path, e);
                has_errors = true;
                continue;
            }
            staged_layer_f_files.push((ino, staging_path.clone(), meta.size));
            staged_installs.push((staging_path, target_path));
            deferred_metadata.push(pending);
        }
    }

    if has_errors || sync_step_barrier(&staging_dir).is_err() {
        error!("Step 1 failed; aborting flush before mutating backend.");
        let _ = std::fs::remove_dir_all(&staging_dir);
        return FlushOutcome::Failed;
    }

    // =========================================================================
    // Step 2: Materialize Layer D & Layer C into staged files (+ fsync barrier)
    // =========================================================================
    for (ino, staging_path, target_size) in &staged_layer_f_files {
        let res = OpenOptions::new().write(true).open(staging_path).and_then(|mut f| {
            if let Some(deps) = layer_d.dependencies.get(ino) {
                if !copy_backend_extents(&deps.extents, &mut f, &layer_m_read, is_cow) {
                    return Err(io::Error::new(io::ErrorKind::Other, "dependency copy failed"));
                }
            }
            if let Some(extents) = layer_f.file_extents.get(ino) {
                if !copy_backend_extents(&extents.extents, &mut f, &layer_m_read, is_cow) {
                    return Err(io::Error::new(io::ErrorKind::Other, "extent copy failed"));
                }
            }
            f.set_len(*target_size)?;
            f.sync_all()
        });
        if let Err(e) = res {
            error!("Failed to execute Layer D for {:?}: {}", staging_path, e);
            has_errors = true;
        }
        if let Some(extents) = layer_f.file_extents.get(ino) {
            collect_layer_c_writes(&extents.extents, staging_path, &mut layer_c_writes);
        }
    }

    let mut modified_backend_inos: BTreeSet<u64> = layer_d.modified_extents.keys().copied().collect();
    for (&ino, stat) in &layer_s.overrides {
        if stat.size.is_some() || stat.min_valid_size.is_some() {
            modified_backend_inos.insert(ino);
        }
    }

    for ino in modified_backend_inos {
        if ino == ROOT_INODE
            || layer_f.inodes.contains_key(&ino)
            || layer_a.is_deleted(ino)
            || layer_t.is_tombstoned(ino)
        {
            continue;
        }
        let orig_path = layer_m_read.get_full_path(ino);
        let Some(target_path) =
            resolve_inode_path(source_dir, ino, &layer_m_read, &layer_f, &reverse_redirects)
        else {
            error!("Broken parent chain for modified backend inode {}", ino);
            has_errors = true;
            continue;
        };

        let staging_path = staging_layer_d_dir.join(format!("m_{}", ino));
        let stat_opt = layer_s.overrides.get(&ino);
        let extents_opt = layer_d.modified_extents.get(&ino);

        let staged_meta = (|| -> io::Result<PendingMetadata> {
            let in_file = File::open(&orig_path)?;
            let orig_meta = in_file.metadata()?;
            let orig_len = orig_meta.len();
            let final_size = stat_opt.and_then(|s| s.size).unwrap_or(orig_len);
            let min_valid = stat_opt.and_then(|s| s.min_valid_size);
            let copy_len = min_valid.map_or(orig_len, |m| m.min(orig_len)).min(final_size);

            let mut out_file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&staging_path)?;

            copy_file_range_with_cow(&in_file, 0, &mut out_file, 0, copy_len, is_cow)?;
            if let Some(extents) = extents_opt {
                if !copy_backend_extents(&extents.extents, &mut out_file, &layer_m_read, is_cow) {
                    return Err(io::Error::new(io::ErrorKind::Other, "backend copy failed"));
                }
            }
            out_file.set_len(final_size)?;
            out_file.sync_all()?;

            Ok(PendingMetadata {
                path: target_path.clone(),
                mode: Some(stat_opt.and_then(|s| s.mode).unwrap_or(orig_meta.mode() & 0o7777)),
                uid: Some(stat_opt.and_then(|s| s.uid).unwrap_or(orig_meta.uid())),
                gid: Some(stat_opt.and_then(|s| s.gid).unwrap_or(orig_meta.gid())),
                atime: stat_opt
                    .and_then(|s| s.atime)
                    .or_else(|| orig_meta.accessed().ok()),
                mtime: stat_opt
                    .and_then(|s| s.mtime)
                    .or_else(|| orig_meta.modified().ok()),
            })
        })();

        match staged_meta {
            Ok(pending) => {
                if let Some(extents) = extents_opt {
                    collect_layer_c_writes(&extents.extents, &staging_path, &mut layer_c_writes);
                }
                staged_installs.push((staging_path, target_path));
                deferred_metadata.push(pending);
            }
            Err(e) => {
                error!("Failed to stage modified backend file {:?}: {}", orig_path, e);
                has_errors = true;
            }
        }
    }

    if !has_errors && !upload_layer_c_writes(&mut layer_c_writes, &staging_dir, &layer_c, is_cow) {
        has_errors = true;
    }

    // Validate redirect sources & build the CommitManifest before any live mutation.
    let mut redirects: Vec<(u64, PathBuf, PathBuf)> = layer_d
        .directory_redirects
        .iter()
        .filter(|&(new_ino, _)| layer_f.inodes.contains_key(new_ino))
        .filter_map(|(&new_ino, &old_ino)| {
            let old_path = layer_m_read.get_full_path(old_ino);
            resolve_inode_path(source_dir, new_ino, &layer_m_read, &layer_f, &reverse_redirects)
                .map(|new_path| (old_ino, old_path, new_path))
        })
        .collect();

    if has_errors || sync_step_barrier(&staging_dir).is_err() {
        error!("Step 2 failed; aborting flush before mutating backend.");
        let _ = std::fs::remove_dir_all(&staging_dir);
        return FlushOutcome::Failed;
    }

    // Collect metadata-only Layer S overrides (entries not re-staged above).
    let staged_paths: FxHashSet<PathBuf> =
        deferred_metadata.iter().map(|m| m.path.clone()).collect();
    for (&ino, stat) in &layer_s.overrides {
        if layer_f.inodes.contains_key(&ino)
            || layer_a.is_deleted(ino)
            || layer_t.is_tombstoned(ino)
        {
            continue;
        }
        let Some(path) =
            resolve_inode_path(source_dir, ino, &layer_m_read, &layer_f, &reverse_redirects)
        else {
            continue;
        };
        if !staged_paths.contains(&path) {
            deferred_metadata.push(PendingMetadata {
                path,
                mode: stat.mode,
                uid: stat.uid,
                gid: stat.gid,
                atime: stat.atime,
                mtime: stat.mtime,
            });
        }
    }

    // =========================================================================
    // Step 3: Build & persist CommitManifest, then execute atomically (+ barrier)
    // =========================================================================
    let mut ops: Vec<ManifestOp> = Vec::new();
    let mut backup_seq = 0u64;

    let redirected_backend_dirs: FxHashSet<u64> = layer_d
        .directory_redirects
        .iter()
        .filter(|&(new_ino, _)| layer_f.inodes.contains_key(new_ino))
        .map(|(_, &old_ino)| old_ino)
        .collect();

    let mut seen_deletes: FxHashSet<PathBuf> = FxHashSet::default();
    let mut paths_to_delete: Vec<PathBuf> = Vec::new();
    for &ino in &layer_a.deleted_inodes {
        if ino != ROOT_INODE && layer_m_read.get_metadata(ino).is_some() {
            let p = layer_m_read.get_full_path(ino);
            if seen_deletes.insert(p.clone()) {
                paths_to_delete.push(p);
            }
        }
    }
    for &ino in &layer_t.tombstoned_inodes {
        if ino != ROOT_INODE
            && !redirected_backend_dirs.contains(&ino)
            && layer_m_read.get_metadata(ino).is_some()
        {
            let p = layer_m_read.get_full_path(ino);
            if seen_deletes.insert(p.clone()) {
                paths_to_delete.push(p);
            }
        }
    }
    paths_to_delete.sort_by(|a, b| b.components().count().cmp(&a.components().count()));
    for path in paths_to_delete {
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) if m.is_dir() => ops.push(ManifestOp::DeleteDir {
                target: path,
                expected_dev: m.dev(),
                expected_ino: m.ino(),
            }),
            Ok(m) => {
                let bak = staging_backup_dir.join(format!("del_{}", backup_seq));
                backup_seq += 1;
                ops.push(ManifestOp::BackupDelete {
                    target: path,
                    expected_dev: m.dev(),
                    expected_ino: m.ino(),
                    backup: bak,
                });
            }
            Err(e) => {
                error!("Failed to stat deleted path {:?}: {}", path, e);
                let _ = std::fs::remove_dir_all(&staging_dir);
                return FlushOutcome::Failed;
            }
        }
    }

    // Evacuate redirected dirs deepest-first, then place shallowest-first.
    redirects.sort_by(|a, b| b.1.components().count().cmp(&a.1.components().count()));
    let mut place_ops: Vec<(PathBuf, u64, u64, PathBuf)> = Vec::new();
    for (old_ino, old_path, new_path) in redirects {
        match std::fs::symlink_metadata(&old_path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Ok(m) => {
                let hold = staging_redirects_dir.join(old_ino.to_string());
                ops.push(ManifestOp::EvacuateDir {
                    src: old_path,
                    expected_dev: m.dev(),
                    expected_ino: m.ino(),
                    hold: hold.clone(),
                });
                place_ops.push((hold, m.dev(), m.ino(), new_path));
            }
            Err(e) => {
                error!("Failed to stat redirect source {:?}: {}", old_path, e);
                let _ = std::fs::remove_dir_all(&staging_dir);
                return FlushOutcome::Failed;
            }
        }
    }
    // Pre-check redirect merges against existing targets (when not evacuated above)
    // before writing the manifest so collisions fail cleanly pre-Step-3.
    place_ops.sort_by(|a, b| a.3.components().count().cmp(&b.3.components().count()));
    for (hold, hold_dev, hold_ino, dst) in place_ops {
        ops.push(ManifestOp::PlaceDir {
            hold,
            hold_dev,
            hold_ino,
            dst,
        });
    }

    layer_f_dirs.sort_by_key(|d| d.path.components().count());
    let mut dir_metadata = redirect_dir_metadata;
    for d in layer_f_dirs {
        ops.push(ManifestOp::CreateDir {
            path: d.path.clone(),
        });
        dir_metadata.push(d);
    }

    for (staged, dst) in staged_installs {
        let s_meta = match std::fs::symlink_metadata(&staged) {
            Ok(m) => m,
            Err(e) => {
                error!("Failed to stat staged file {:?}: {}", staged, e);
                let _ = std::fs::remove_dir_all(&staging_dir);
                return FlushOutcome::Failed;
            }
        };
        let bak = staging_backup_dir.join(format!("rep_{}", backup_seq));
        backup_seq += 1;
        ops.push(ManifestOp::InstallFile {
            staged,
            staged_dev: s_meta.dev(),
            staged_ino: s_meta.ino(),
            dst,
            backup: Some(bak),
        });
    }

    dir_metadata.sort_by(|a, b| b.path.components().count().cmp(&a.path.components().count()));
    deferred_metadata.extend(dir_metadata);

    let manifest = CommitManifest {
        ops,
        metadata: deferred_metadata,
    };
    if let Err(e) = save_manifest(&manifest_path, &manifest).and_then(|()| sync_step_barrier(&staging_dir)) {
        error!("Failed to persist commit manifest {:?}: {}", manifest_path, e);
        let _ = std::fs::remove_dir_all(&staging_dir);
        return FlushOutcome::Failed;
    }

    if let Err(e) = execute_manifest(&manifest, source_path) {
        error!(
            "Step 3 manifest execution failed ({}); preserving {:?} for roll-forward resume.",
            e, staging_dir
        );
        return FlushOutcome::Failed;
    }

    if let Err(e) = sync_step_barrier(source_path) {
        error!("Step 3 sync barrier failed ({}); preserving {:?}.", e, staging_dir);
        return FlushOutcome::Failed;
    }

    // Clear the NVMe WAL + stage.bin AFTER Step 3 is durable on the HDD and BEFORE
    // finalize_staging unlinks commit_manifest.json, preventing double-replay on crash.
    clear_overlay_guards(
        &mut layer_f,
        &mut layer_d,
        &mut layer_a,
        &mut layer_t,
        &mut layer_s,
        &mut layer_c,
    );
    if let Err(e) = overlay.clear_wal() {
        error!("Failed to clear NVMe WAL after Step 3 commit: {}", e);
        return FlushOutcome::Failed;
    }

    // =========================================================================
    // Step 4: Finalize (remove manifest, remove backups, sync, rescan)
    // =========================================================================
    if let Err(e) = finalize_staging(&staging_dir, &manifest_path, source_path) {
        error!("Step 4 final cleanup failed: {}", e);
        return FlushOutcome::Failed;
    }

    drop(layer_m_read);
    if let Err(e) = layer_m.write().rescan() {
        error!("Flush committed, but LayerM::rescan() failed: {}", e);
        return FlushOutcome::CommittedRescanFailed;
    }

    info!("4-step roll-forward flush complete!");
    FlushOutcome::Committed
}
