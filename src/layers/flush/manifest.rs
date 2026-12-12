use super::fs_ops::{
    apply_pending_metadata, check_dir_merge_conflicts, move_remaining_dir_contents,
    sync_step_barrier, PendingMetadata,
};
use super::OWNED_MARKER;
use crate::fuse::STAGING_DIR_NAME;
use log::{error, info};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) const MANIFEST_FILE: &str = "commit_manifest.json";

#[derive(Serialize, Deserialize)]
pub(super) struct CommitManifest {
    pub ops: Vec<ManifestOp>,
    pub metadata: Vec<PendingMetadata>,
}

#[derive(Serialize, Deserialize)]
pub(super) enum ManifestOp {
    /// Moves a deleted file/symlink into `backup` (matched by `(expected_dev, expected_ino)`).
    BackupDelete {
        target: PathBuf,
        expected_dev: u64,
        expected_ino: u64,
        backup: PathBuf,
    },
    /// Removes an empty deleted directory (matched by `(expected_dev, expected_ino)`).
    DeleteDir {
        target: PathBuf,
        expected_dev: u64,
        expected_ino: u64,
    },
    /// Evacuates a redirected directory from `src` into `hold`.
    EvacuateDir {
        src: PathBuf,
        expected_dev: u64,
        expected_ino: u64,
        hold: PathBuf,
    },
    /// Places an evacuated directory from `hold` into `dst`.
    PlaceDir {
        hold: PathBuf,
        hold_dev: u64,
        hold_ino: u64,
        dst: PathBuf,
    },
    /// Creates a new directory (idempotent).
    CreateDir { path: PathBuf },
    /// Installs a staged file/symlink (`staged` -> `dst`), backing up any existing `dst` first.
    InstallFile {
        staged: PathBuf,
        staged_dev: u64,
        staged_ino: u64,
        dst: PathBuf,
        backup: Option<PathBuf>,
    },
}

pub(super) fn save_manifest(path: &Path, manifest: &CommitManifest) -> io::Result<()> {
    let json = serde_json::to_vec(manifest)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "manifest path has no file name")
    })?;
    let mut tmp_name = name.to_os_string();
    tmp_name.push(".tmp");
    let tmp_path = path.with_file_name(tmp_name);

    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp_path)?;
    f.write_all(&json)?;
    f.sync_all()?;
    drop(f);

    std::fs::rename(&tmp_path, path)?;
    if let Some(parent) = path.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

pub(super) fn load_manifest(path: &Path) -> io::Result<CommitManifest> {
    let data = std::fs::read(path)?;
    serde_json::from_slice(&data).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

fn matches_id(meta: &std::fs::Metadata, dev: u64, ino: u64) -> bool {
    meta.dev() == dev && meta.ino() == ino
}

fn merge_receipt_path(hold: &Path) -> io::Result<PathBuf> {
    let name = hold.file_name().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "hold path has no file name")
    })?;
    let mut receipt_name = name.to_os_string();
    receipt_name.push(".merged");
    Ok(hold.with_file_name(receipt_name))
}

fn write_merge_receipt(hold: &Path, dst_dev: u64, dst_ino: u64) -> io::Result<()> {
    let receipt = merge_receipt_path(hold)?;
    let mut f = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&receipt)?;
    writeln!(f, "{}:{}", dst_dev, dst_ino)?;
    f.sync_all()?;

    // The receipt's contents are durable now; sync its parent entry before the
    // caller removes the hold directory. Otherwise a crash could persist the
    // hold removal but lose the receipt needed to verify the completed merge.
    let parent = receipt.parent().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidInput, "receipt path has no parent")
    })?;
    File::open(parent)?.sync_all()
}

fn read_merge_receipt(hold: &Path) -> io::Result<Option<(u64, u64)>> {
    let receipt = merge_receipt_path(hold)?;
    match std::fs::read_to_string(&receipt) {
        Ok(contents) => {
            let trimmed = contents.trim();
            let (dev_s, ino_s) = trimmed.split_once(':').ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "malformed merge receipt")
            })?;
            let dev = dev_s.parse::<u64>().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad dev in receipt: {}", e))
            })?;
            let ino = ino_s.parse::<u64>().map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("bad ino in receipt: {}", e))
            })?;
            Ok(Some((dev, ino)))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn verify_dir_placed(hold: &Path, hold_dev: u64, hold_ino: u64, dst: &Path) -> io::Result<()> {
    let dst_meta = std::fs::symlink_metadata(dst).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("hold {:?} missing and destination {:?} is missing", hold, dst),
            )
        } else {
            e
        }
    })?;
    if !dst_meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("hold {:?} missing and destination {:?} is not a directory", hold, dst),
        ));
    }
    if matches_id(&dst_meta, hold_dev, hold_ino) {
        return Ok(());
    }
    if let Some((expected_dst_dev, expected_dst_ino)) = read_merge_receipt(hold)? {
        if matches_id(&dst_meta, expected_dst_dev, expected_dst_ino) {
            return Ok(());
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "hold {:?} missing and destination {:?} does not match expected directory inode",
            hold, dst
        ),
    ))
}

fn paired_place_already_done(ops: &[ManifestOp], hold: &Path, dev: u64, ino: u64) -> bool {
    ops.iter().any(|op| match op {
        ManifestOp::PlaceDir {
            hold: p_hold,
            hold_dev,
            hold_ino,
            dst,
        } if p_hold == hold && *hold_dev == dev && *hold_ino == ino => {
            verify_dir_placed(p_hold, *hold_dev, *hold_ino, dst).is_ok()
        }
        _ => false,
    })
}

/// Executes all operations in `manifest` idempotently so an interrupted Step 3
/// can be safely rolled forward on retry/restart.
pub(super) fn execute_manifest(manifest: &CommitManifest, sync_root: &Path) -> io::Result<()> {
    let mut in_prepare_phase = true;
    for op in &manifest.ops {
        let is_prepare_op = matches!(
            op,
            ManifestOp::BackupDelete { .. }
                | ManifestOp::DeleteDir { .. }
                | ManifestOp::EvacuateDir { .. }
        );
        if in_prepare_phase && !is_prepare_op {
            // Ensure backups and evacuated hold directories are durable on storage
            // before any destination paths are created, placed, or overwritten.
            sync_step_barrier(sync_root)?;
            in_prepare_phase = false;
        }
        match op {
            ManifestOp::BackupDelete {
                target,
                expected_dev,
                expected_ino,
                backup,
            } => match std::fs::symlink_metadata(backup) {
                Ok(b_meta) => {
                    if !matches_id(&b_meta, *expected_dev, *expected_ino) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("backup {:?} has unexpected inode", backup),
                        ));
                    }
                    match std::fs::symlink_metadata(target) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Ok(t_meta) if !matches_id(&t_meta, *expected_dev, *expected_ino) => {}
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "backup {:?} already exists while target {:?} still has expected inode",
                                    backup, target
                                ),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(target) {
                        Ok(t_meta) if matches_id(&t_meta, *expected_dev, *expected_ino) => {
                            if let Some(parent) = backup.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            std::fs::rename(target, backup)?;
                        }
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "backup {:?} missing and target {:?} has unexpected inode",
                                    backup, target
                                ),
                            ));
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            return Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                format!(
                                    "both backup {:?} and delete target {:?} are missing",
                                    backup, target
                                ),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            },
            ManifestOp::DeleteDir {
                target,
                expected_dev,
                expected_ino,
            } => match std::fs::symlink_metadata(target) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Ok(m) if matches_id(&m, *expected_dev, *expected_ino) => {
                    std::fs::remove_dir(target)?;
                }
                Ok(_) => {} // Already replaced by a subsequent operation
                Err(e) => return Err(e),
            },
            ManifestOp::EvacuateDir {
                src,
                expected_dev,
                expected_ino,
                hold,
            } => match std::fs::symlink_metadata(hold) {
                Ok(h_meta) => {
                    if !matches_id(&h_meta, *expected_dev, *expected_ino) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("hold {:?} has unexpected inode", hold),
                        ));
                    }
                    match std::fs::symlink_metadata(src) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Ok(s_meta) if !matches_id(&s_meta, *expected_dev, *expected_ino) => {}
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "hold {:?} already exists while src {:?} still has expected inode",
                                    hold, src
                                ),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    match std::fs::symlink_metadata(src) {
                        Ok(m) if matches_id(&m, *expected_dev, *expected_ino) => {
                            if let Some(parent) = hold.parent() {
                                std::fs::create_dir_all(parent)?;
                            }
                            std::fs::rename(src, hold)?;
                        }
                        Ok(_) if paired_place_already_done(&manifest.ops, hold, *expected_dev, *expected_ino) => {}
                        Err(e)
                            if e.kind() == io::ErrorKind::NotFound
                                && paired_place_already_done(&manifest.ops, hold, *expected_dev, *expected_ino) => {}
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "hold {:?} missing and redirect source {:?} has unexpected inode",
                                    hold, src
                                ),
                            ));
                        }
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            return Err(io::Error::new(
                                io::ErrorKind::NotFound,
                                format!(
                                    "hold {:?} missing and redirect source {:?} is missing",
                                    hold, src
                                ),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            },
            ManifestOp::PlaceDir {
                hold,
                hold_dev,
                hold_ino,
                dst,
            } => match std::fs::symlink_metadata(hold) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    verify_dir_placed(hold, *hold_dev, *hold_ino, dst)?;
                }
                Ok(m) if matches_id(&m, *hold_dev, *hold_ino) => {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    match std::fs::symlink_metadata(dst) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {
                            std::fs::rename(hold, dst)?;
                        }
                        Ok(dst_meta) if dst_meta.is_dir() => {
                            check_dir_merge_conflicts(hold, dst)?;
                            move_remaining_dir_contents(hold, dst)?;
                            write_merge_receipt(hold, dst_meta.dev(), dst_meta.ino())?;
                            std::fs::remove_dir(hold)?;
                        }
                        Ok(_) => {
                            return Err(io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                format!("redirect target {:?} exists and is not a directory", dst),
                            ));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unexpected inode at hold path {:?}", hold),
                    ));
                }
                Err(e) => return Err(e),
            },
            ManifestOp::CreateDir { path } => {
                std::fs::create_dir_all(path)?;
                if !std::fs::symlink_metadata(path)?.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("create_dir target {:?} is not a directory", path),
                    ));
                }
            }
            ManifestOp::InstallFile {
                staged,
                staged_dev,
                staged_ino,
                dst,
                backup,
            } => match std::fs::symlink_metadata(staged) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let dst_meta = std::fs::symlink_metadata(dst)?;
                    if !matches_id(&dst_meta, *staged_dev, *staged_ino) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("staged {:?} missing and {:?} has wrong inode", staged, dst),
                        ));
                    }
                }
                Ok(s_meta) if matches_id(&s_meta, *staged_dev, *staged_ino) => {
                    if let Some(parent) = dst.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    match std::fs::symlink_metadata(dst) {
                        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                        Ok(dst_meta) if matches_id(&dst_meta, *staged_dev, *staged_ino) => {}
                        Ok(dst_meta) if dst_meta.is_dir() => {
                            return Err(io::Error::new(
                                io::ErrorKind::AlreadyExists,
                                format!("install target {:?} is an existing directory", dst),
                            ));
                        }
                        Ok(_) => {
                            if let Some(bak) = backup {
                                match std::fs::symlink_metadata(bak) {
                                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                                        if let Some(bp) = bak.parent() {
                                            std::fs::create_dir_all(bp)?;
                                        }
                                        std::fs::rename(dst, bak)?;
                                    }
                                    Ok(_) => {
                                        return Err(io::Error::new(
                                            io::ErrorKind::AlreadyExists,
                                            format!(
                                                "backup {:?} already exists while {:?} still holds an unreplaced target",
                                                bak, dst
                                            ),
                                        ));
                                    }
                                    Err(e) => return Err(e),
                                }
                            }
                        }
                        Err(e) => return Err(e),
                    }
                    std::fs::rename(staged, dst)?;
                }
                Ok(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("staged {:?} has unexpected inode", staged),
                    ));
                }
                Err(e) => return Err(e),
            },
        }
    }

    for meta in &manifest.metadata {
        match std::fs::symlink_metadata(&meta.path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Ok(_) => apply_pending_metadata(meta)?,
            Err(e) => return Err(e),
        }
    }

    Ok(())
}

/// Removes `commit_manifest.json` durably before deleting staging contents so a
/// crash mid-cleanup can never re-run roll-forward without backups/receipts.
pub(super) fn finalize_staging(
    staging_dir: &Path,
    manifest_path: &Path,
    source_path: &Path,
) -> io::Result<()> {
    match std::fs::remove_file(manifest_path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    File::open(staging_dir)?.sync_all()?;
    sync_step_barrier(source_path)?;

    std::fs::remove_dir_all(staging_dir)?;
    sync_step_barrier(source_path)
}

/// Resumes an interrupted flush if `<source_dir>/.mantle_staging/commit_manifest.json`
/// exists, invoking `before_finalize` after Step 3 commits and before `commit_manifest.json`
/// is unlinked.
pub(super) fn resume_interrupted_flush_with<F>(
    source_dir: &str,
    before_finalize: F,
) -> io::Result<bool>
where
    F: FnOnce() -> io::Result<()>,
{
    let source_path = Path::new(source_dir);
    let staging_dir = source_path.join(STAGING_DIR_NAME);
    match std::fs::symlink_metadata(&staging_dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    }

    let manifest_path = staging_dir.join(MANIFEST_FILE);
    match std::fs::symlink_metadata(&manifest_path) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if staging_dir.join(OWNED_MARKER).exists() {
                std::fs::remove_dir_all(&staging_dir)?;
                sync_step_barrier(source_path)?;
            }
            return Ok(false);
        }
        Err(e) => return Err(e),
    }

    info!("Resuming interrupted flush from manifest at {:?}", manifest_path);
    let manifest = load_manifest(&manifest_path)?;
    if let Err(e) = execute_manifest(&manifest, source_path) {
        error!("Roll-forward resume failed: {}", e);
        return Err(e);
    }
    sync_step_barrier(source_path)?;
    before_finalize()?;
    finalize_staging(&staging_dir, &manifest_path, source_path)?;
    Ok(true)
}

/// Resumes an interrupted flush if `<source_dir>/.mantle_staging/commit_manifest.json`
/// exists, rolling forward any remaining operations and cleaning up staging.
pub fn resume_interrupted_flush(source_dir: &str) -> io::Result<bool> {
    resume_interrupted_flush_with(source_dir, || Ok(()))
}
