use super::fs_ops::apply_file_times;
use super::manifest::{save_manifest, CommitManifest, ManifestOp, MANIFEST_FILE};
use super::*;
use crate::layers::extent::{Extent, ExtentList};
use crate::layers::layer_f::NewInodeMeta;
use crate::layers::layer_m::ROOT_INODE;
use crate::layers::layer_s::StatOverride;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "mantle_flush_{}_{}_{}",
        label,
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn setup_state(backend: &Path) -> (Arc<RwLock<LayerM>>, Arc<MantleOverlay>, Arc<RwLock<()>>) {
    (
        Arc::new(RwLock::new(LayerM::new(backend).unwrap())),
        Arc::new(MantleOverlay::new().unwrap()),
        Arc::new(RwLock::new(())),
    )
}

fn meta(name: &str, parent: u64, kind: fuser::FileType, size: u64, mode: u32) -> NewInodeMeta {
    let now = SystemTime::now();
    NewInodeMeta {
        name: name.into(),
        parent,
        kind,
        size,
        mtime: now,
        ctime: now,
        atime: now,
        mode,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
    }
}

fn redirect_dir(overlay: &MantleOverlay, old_ino: u64, parent: u64, new_name: &str) {
    overlay.layer_t.write().tombstone(old_ino);
    let mut lf = overlay.layer_f.write();
    lf.inodes
        .insert(old_ino, meta(new_name, parent, fuser::FileType::Directory, 4096, 0o755));
    lf.add_child(parent, old_ino, new_name.into());
    overlay.layer_d.write().add_redirect(old_ino, old_ino);
}

#[test]
fn test_flush_new_file_and_nested_dir() {
    let backend = temp_dir("new_file");
    let (layer_m, overlay, lock) = setup_state(&backend);

    {
        let mut lf = overlay.layer_f.write();
        let dir_ino = lf.allocate_inode();
        lf.inodes.insert(dir_ino, meta("sub", ROOT_INODE, fuser::FileType::Directory, 4096, 0o755));
        lf.add_child(ROOT_INODE, dir_ino, "sub".into());

        let file_ino = lf.allocate_inode();
        let cid = overlay.layer_c.write().write_block(b"hello mantle").unwrap();
        lf.inodes.insert(file_ino, meta("note.txt", dir_ino, fuser::FileType::RegularFile, 12, 0o640));
        lf.add_child(dir_ino, file_ino, "note.txt".into());
        lf.file_extents.insert(
            file_ino,
            ExtentList {
                extents: vec![Extent::LayerC { file_offset: 0, cache_id: cid, offset: 0, length: 12 }],
            },
        );
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(backend.join("sub").join("note.txt")).unwrap(), b"hello mantle");
    assert!(overlay.layer_f.read().inodes.is_empty());
    assert!(overlay.layer_c.read().blocks.is_empty());

    let lm = layer_m.read();
    let sub_ino = lm.lookup_ino(ROOT_INODE, OsStr::new("sub")).unwrap();
    assert!(lm.lookup_ino(sub_ino, OsStr::new("note.txt")).is_some());
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_mid_file_overwrite_without_explicit_backend_extents() {
    let backend = temp_dir("real_overwrite");
    fs::write(backend.join("data.bin"), b"1234567890").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let file_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("data.bin")).unwrap();
    let cid = overlay.layer_c.write().write_block(b"ABC").unwrap();
    overlay.layer_d.write().modified_extents.insert(
        file_ino,
        ExtentList {
            extents: vec![Extent::LayerC { file_offset: 3, cache_id: cid, offset: 0, length: 3 }],
        },
    );
    overlay.layer_s.write().overrides.insert(
        file_ino,
        StatOverride { mode: Some(0o600), ..Default::default() },
    );

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(backend.join("data.bin")).unwrap(), b"123ABC7890");
    assert_eq!(fs::metadata(backend.join("data.bin")).unwrap().permissions().mode() & 0o777, 0o600);
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_preserves_backend_mode_and_mtime_on_readonly_file() {
    let backend = temp_dir("preserve_meta");
    let file_path = backend.join("ro.bin");
    fs::write(&file_path, b"abcdef").unwrap();
    let fixed_mtime = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    apply_file_times(&file_path, None, Some(fixed_mtime)).unwrap();
    fs::set_permissions(&file_path, PermissionsExt::from_mode(0o444)).unwrap();

    let (layer_m, overlay, lock) = setup_state(&backend);
    let file_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("ro.bin")).unwrap();
    let cid = overlay.layer_c.write().write_block(b"XY").unwrap();
    overlay.layer_d.write().modified_extents.insert(
        file_ino,
        ExtentList {
            extents: vec![Extent::LayerC { file_offset: 2, cache_id: cid, offset: 0, length: 2 }],
        },
    );

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(&file_path).unwrap(), b"abXYef");
    let m = fs::metadata(&file_path).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o444);
    assert_eq!(m.modified().unwrap(), fixed_mtime);

    let _ = fs::set_permissions(&file_path, PermissionsExt::from_mode(0o644));
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_pure_truncate_and_shrink_then_extend() {
    let backend = temp_dir("truncate");
    fs::write(backend.join("shrink.bin"), b"0123456789").unwrap();
    fs::write(backend.join("reextend.bin"), b"0123456789").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let (shrink_ino, reextend_ino) = {
        let lm = layer_m.read();
        (
            lm.lookup_ino(ROOT_INODE, OsStr::new("shrink.bin")).unwrap(),
            lm.lookup_ino(ROOT_INODE, OsStr::new("reextend.bin")).unwrap(),
        )
    };
    {
        let mut ls = overlay.layer_s.write();
        ls.overrides.insert(
            shrink_ino,
            StatOverride { size: Some(4), min_valid_size: Some(4), ..Default::default() },
        );
        ls.overrides.insert(
            reextend_ino,
            StatOverride { size: Some(8), min_valid_size: Some(3), ..Default::default() },
        );
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(backend.join("shrink.bin")).unwrap(), b"0123");
    assert_eq!(fs::read(backend.join("reextend.bin")).unwrap(), b"012\0\0\0\0\0");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_new_file_inside_nested_subdir_of_moved_dir() {
    let backend = temp_dir("nested_moved");
    fs::create_dir_all(backend.join("dir1").join("sub")).unwrap();
    fs::write(backend.join("dir1").join("sub").join("old.txt"), b"old").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let (dir1_ino, sub_ino) = {
        let lm = layer_m.read();
        let d = lm.lookup_ino(ROOT_INODE, OsStr::new("dir1")).unwrap();
        (d, lm.lookup_ino(d, OsStr::new("sub")).unwrap())
    };
    redirect_dir(&overlay, dir1_ino, ROOT_INODE, "dir2");

    {
        let mut lf = overlay.layer_f.write();
        let new_ino = lf.allocate_inode();
        let cid = overlay.layer_c.write().write_block(b"nested").unwrap();
        lf.inodes.insert(new_ino, meta("new.txt", sub_ino, fuser::FileType::RegularFile, 6, 0o644));
        lf.add_child(sub_ino, new_ino, "new.txt".into());
        lf.file_extents.insert(
            new_ino,
            ExtentList {
                extents: vec![Extent::LayerC { file_offset: 0, cache_id: cid, offset: 0, length: 6 }],
            },
        );
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert!(!backend.join("dir1").exists());
    assert_eq!(fs::read(backend.join("dir2").join("sub").join("old.txt")).unwrap(), b"old");
    assert_eq!(fs::read(backend.join("dir2").join("sub").join("new.txt")).unwrap(), b"nested");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_parent_and_child_moved_simultaneously_and_dir_swap() {
    let backend = temp_dir("swap_nested");
    fs::create_dir_all(backend.join("a").join("b")).unwrap();
    fs::write(backend.join("a").join("b").join("b_file.txt"), b"from_b").unwrap();
    fs::write(backend.join("a").join("a_file.txt"), b"from_a").unwrap();
    fs::create_dir_all(backend.join("swap1")).unwrap();
    fs::write(backend.join("swap1").join("same.txt"), b"one").unwrap();
    fs::create_dir_all(backend.join("swap2")).unwrap();
    fs::write(backend.join("swap2").join("same.txt"), b"two").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let (a_ino, b_ino, s1_ino, s2_ino) = {
        let lm = layer_m.read();
        let a = lm.lookup_ino(ROOT_INODE, OsStr::new("a")).unwrap();
        let b = lm.lookup_ino(a, OsStr::new("b")).unwrap();
        let s1 = lm.lookup_ino(ROOT_INODE, OsStr::new("swap1")).unwrap();
        let s2 = lm.lookup_ino(ROOT_INODE, OsStr::new("swap2")).unwrap();
        (a, b, s1, s2)
    };

    redirect_dir(&overlay, a_ino, ROOT_INODE, "x");
    {
        let mut lf = overlay.layer_f.write();
        let sub_ino = lf.allocate_inode();
        lf.inodes.insert(sub_ino, meta("sub", a_ino, fuser::FileType::Directory, 4096, 0o755));
        lf.add_child(a_ino, sub_ino, "sub".into());
        drop(lf);
        redirect_dir(&overlay, b_ino, sub_ino, "y");
    }
    redirect_dir(&overlay, s1_ino, ROOT_INODE, "swap2");
    redirect_dir(&overlay, s2_ino, ROOT_INODE, "swap1");

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert!(!backend.join("a").exists());
    assert_eq!(fs::read(backend.join("x").join("a_file.txt")).unwrap(), b"from_a");
    assert_eq!(fs::read(backend.join("x").join("sub").join("y").join("b_file.txt")).unwrap(), b"from_b");
    assert_eq!(fs::read(backend.join("swap1").join("same.txt")).unwrap(), b"two");
    assert_eq!(fs::read(backend.join("swap2").join("same.txt")).unwrap(), b"one");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_many_files_avoids_emfile() {
    let backend = temp_dir("many_files");
    let (layer_m, overlay, lock) = setup_state(&backend);

    {
        let mut lf = overlay.layer_f.write();
        let mut lc = overlay.layer_c.write();
        for i in 0..1500u64 {
            let name = format!("f_{}.txt", i);
            let ino = lf.allocate_inode();
            let payload = format!("payload_{}", i);
            let cid = lc.write_block(payload.as_bytes()).unwrap();
            lf.inodes.insert(
                ino,
                meta(&name, ROOT_INODE, fuser::FileType::RegularFile, payload.len() as u64, 0o644),
            );
            lf.add_child(ROOT_INODE, ino, name.into());
            lf.file_extents.insert(
                ino,
                ExtentList {
                    extents: vec![Extent::LayerC {
                        file_offset: 0,
                        cache_id: cid,
                        offset: 0,
                        length: payload.len() as u64,
                    }],
                },
            );
        }
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(backend.join("f_0.txt")).unwrap(), b"payload_0");
    assert_eq!(fs::read(backend.join("f_1499.txt")).unwrap(), b"payload_1499");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_deep_deleted_tree_and_delete_failure_reports_error() {
    let backend = temp_dir("deep_del");
    fs::create_dir_all(backend.join("tree").join("sub")).unwrap();
    fs::write(backend.join("tree").join("sub").join("leaf.txt"), b"leaf").unwrap();
    fs::create_dir_all(backend.join("nonempty")).unwrap();
    fs::write(backend.join("nonempty").join("keep.txt"), b"keep").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let (tree_ino, sub_ino, leaf_ino, nonempty_ino) = {
        let lm = layer_m.read();
        let t = lm.lookup_ino(ROOT_INODE, OsStr::new("tree")).unwrap();
        let s = lm.lookup_ino(t, OsStr::new("sub")).unwrap();
        let l = lm.lookup_ino(s, OsStr::new("leaf.txt")).unwrap();
        let n = lm.lookup_ino(ROOT_INODE, OsStr::new("nonempty")).unwrap();
        (t, s, l, n)
    };
    {
        let mut la = overlay.layer_a.write();
        la.mark_deleted(tree_ino);
        la.mark_deleted(sub_ino);
        la.mark_deleted(leaf_ino);
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert!(!backend.join("tree").exists());

    overlay.layer_a.write().mark_deleted(nonempty_ino);
    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Failed
    );
    assert!(overlay.layer_a.read().is_deleted(nonempty_ino));
    assert!(backend.join("nonempty").join("keep.txt").exists());
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_partial_merge_collision_resumes_after_conflict_resolved() {
    let backend = temp_dir("partial_collision");
    fs::create_dir_all(backend.join("src_dir")).unwrap();
    fs::write(backend.join("src_dir").join("ok.txt"), b"ok_src").unwrap();
    fs::write(backend.join("src_dir").join("dup.txt"), b"from_src").unwrap();
    fs::create_dir_all(backend.join("dst_dir")).unwrap();
    fs::write(backend.join("dst_dir").join("dup.txt"), b"from_dst").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let src_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("src_dir")).unwrap();
    redirect_dir(&overlay, src_ino, ROOT_INODE, "dst_dir");

    // Collision aborts Step 3 and preserves manifest + evacuated hold directory.
    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Failed
    );
    assert_eq!(fs::read(backend.join("dst_dir").join("dup.txt")).unwrap(), b"from_dst");
    assert!(!backend.join("dst_dir").join("ok.txt").exists());
    assert!(backend.join(STAGING_DIR_NAME).join(MANIFEST_FILE).exists());

    // Once conflict is cleared, roll-forward resume finishes cleanly.
    fs::remove_file(backend.join("dst_dir").join("dup.txt")).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert_eq!(fs::read(backend.join("dst_dir").join("ok.txt")).unwrap(), b"ok_src");
    assert_eq!(fs::read(backend.join("dst_dir").join("dup.txt")).unwrap(), b"from_src");
    assert!(!backend.join(STAGING_DIR_NAME).exists());
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_roll_forward_resume_after_partial_step3_interruption() {
    let backend = temp_dir("roll_forward");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let backup_dir = staging_dir.join("backup");
    fs::create_dir_all(&backup_dir).unwrap();

    // Case 1: old.txt was already backed up to backup/del_0 (Step 3 stopped mid-way).
    // Case 2: replace.txt was deleted/backed up to backup/del_1 AND the new replace.txt
    //         was ALREADY installed (so replaying BackupDelete must NOT touch replacement!).
    // Case 3: pending.txt is still staged and not yet installed.
    fs::write(backup_dir.join("del_0"), b"old_deleted").unwrap();
    let del0_meta = fs::symlink_metadata(backup_dir.join("del_0")).unwrap();
    fs::write(backup_dir.join("del_1"), b"replaced_orig").unwrap();
    let del1_meta = fs::symlink_metadata(backup_dir.join("del_1")).unwrap();
    fs::write(backend.join("replace.txt"), b"new_replacement").unwrap();
    let rep_meta = fs::symlink_metadata(backend.join("replace.txt")).unwrap();

    let staged_pending = staging_dir.join("layer_f").join("100");
    fs::create_dir_all(staged_pending.parent().unwrap()).unwrap();
    fs::write(&staged_pending, b"pending_data").unwrap();
    let pend_meta = fs::symlink_metadata(&staged_pending).unwrap();

    let manifest = CommitManifest {
        ops: vec![
            ManifestOp::BackupDelete {
                target: backend.join("old.txt"),
                expected_dev: del0_meta.dev(),
                expected_ino: del0_meta.ino(),
                backup: backup_dir.join("del_0"),
            },
            ManifestOp::BackupDelete {
                target: backend.join("replace.txt"),
                expected_dev: del1_meta.dev(),
                expected_ino: del1_meta.ino(),
                backup: backup_dir.join("del_1"),
            },
            ManifestOp::InstallFile {
                staged: staging_dir.join("layer_f").join("99"), // Already moved to replace.txt!
                staged_dev: rep_meta.dev(),
                staged_ino: rep_meta.ino(),
                dst: backend.join("replace.txt"),
                backup: Some(backup_dir.join("rep_0")),
            },
            ManifestOp::InstallFile {
                staged: staged_pending,
                staged_dev: pend_meta.dev(),
                staged_ino: pend_meta.ino(),
                dst: backend.join("sub").join("pending.txt"),
                backup: None,
            },
        ],
        metadata: vec![],
    };
    save_manifest(&staging_dir.join(MANIFEST_FILE), &manifest).unwrap();

    assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert!(!backend.join("old.txt").exists());
    assert_eq!(fs::read(backend.join("replace.txt")).unwrap(), b"new_replacement");
    assert_eq!(fs::read(backend.join("sub").join("pending.txt")).unwrap(), b"pending_data");
    assert!(!staging_dir.exists());
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_renamed_symlink_and_cow_probe_isolation() {
    let backend = temp_dir("symlink_rename_cow");
    fs::write(backend.join(".mantle_cow_test_a"), b"user_a").unwrap();
    fs::write(backend.join(".mantle_cow_test_b"), b"user_b").unwrap();
    std::os::unix::fs::symlink("/nonexistent/target", backend.join("old_link")).unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let link_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("old_link")).unwrap();
    overlay.layer_t.write().tombstone(link_ino);
    {
        let mut lf = overlay.layer_f.write();
        lf.inodes.insert(link_ino, meta("new_link", ROOT_INODE, fuser::FileType::Symlink, 0, 0o777));
        lf.add_child(ROOT_INODE, link_ino, "new_link".into());
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert!(fs::symlink_metadata(backend.join("old_link")).is_err());
    let new_meta = fs::symlink_metadata(backend.join("new_link")).unwrap();
    assert!(new_meta.file_type().is_symlink());
    assert_eq!(fs::read_link(backend.join("new_link")).unwrap(), PathBuf::from("/nonexistent/target"));
    assert_eq!(fs::read(backend.join(".mantle_cow_test_a")).unwrap(), b"user_a");
    assert_eq!(fs::read(backend.join(".mantle_cow_test_b")).unwrap(), b"user_b");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_redirect_stat_error_aborts_instead_of_skipping() {
    let backend = temp_dir("redirect_stat_err");
    fs::create_dir_all(backend.join("parent_dir").join("old_dir")).unwrap();
    fs::write(backend.join("parent_dir").join("old_dir").join("f.txt"), b"x").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let old_dir_ino = {
        let lm = layer_m.read();
        let p = lm.lookup_ino(ROOT_INODE, OsStr::new("parent_dir")).unwrap();
        lm.lookup_ino(p, OsStr::new("old_dir")).unwrap()
    };
    redirect_dir(&overlay, old_dir_ino, ROOT_INODE, "new_dir");

    fs::remove_dir_all(backend.join("parent_dir")).unwrap();
    fs::write(backend.join("parent_dir"), b"not a dir").unwrap();

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Failed
    );
    assert!(!backend.join("new_dir").exists());
    assert!(overlay.layer_d.read().directory_redirects.contains_key(&old_dir_ino));
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_preserves_unowned_staging_dir() {
    let backend = temp_dir("unowned_staging");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    fs::create_dir_all(&staging_dir).unwrap();
    fs::write(staging_dir.join("user_file.txt"), b"keep me").unwrap();

    let (layer_m, overlay, lock) = setup_state(&backend);
    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Failed
    );
    assert_eq!(fs::read(staging_dir.join("user_file.txt")).unwrap(), b"keep me");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_flush_layer_f_with_mixed_backend_and_layer_c_extents() {
    let backend = temp_dir("mixed_layerf");
    fs::write(backend.join("src.bin"), b"0123456789").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    let src_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("src.bin")).unwrap();
    let cid = overlay.layer_c.write().write_block(b"PATCH").unwrap();

    {
        let mut lf = overlay.layer_f.write();
        let dst_ino = lf.allocate_inode();
        lf.inodes.insert(
            dst_ino,
            meta("dst.bin", ROOT_INODE, fuser::FileType::RegularFile, 10, 0o644),
        );
        lf.add_child(ROOT_INODE, dst_ino, "dst.bin".into());
        lf.file_extents.insert(
            dst_ino,
            ExtentList {
                extents: vec![
                    Extent::Backend {
                        file_offset: 0,
                        ino: src_ino,
                        offset: 0,
                        length: 3,
                    },
                    Extent::LayerC {
                        file_offset: 3,
                        cache_id: cid,
                        offset: 0,
                        length: 5,
                    },
                    Extent::Backend {
                        file_offset: 8,
                        ino: src_ino,
                        offset: 8,
                        length: 2,
                    },
                ],
            },
        );
    }

    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    assert_eq!(fs::read(backend.join("dst.bin")).unwrap(), b"012PATCH89");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_place_dir_hold_missing_fails_when_dst_missing_or_wrong() {
    let backend = temp_dir("place_hold_missing");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let redirects_dir = staging_dir.join("redirects");
    fs::create_dir_all(&redirects_dir).unwrap();
    let manifest_path = staging_dir.join(MANIFEST_FILE);

    // 1. hold missing and dst missing -> fails, manifest & staging preserved.
    let missing_hold = redirects_dir.join("10");
    let dst = backend.join("dst");
    let m1 = CommitManifest {
        ops: vec![ManifestOp::PlaceDir {
            hold: missing_hold.clone(),
            hold_dev: 1,
            hold_ino: 10,
            dst: dst.clone(),
        }],
        metadata: vec![],
    };
    save_manifest(&manifest_path, &m1).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());
    assert!(manifest_path.exists());

    // 2. hold missing and dst is a regular file -> fails, manifest preserved.
    fs::write(&dst, b"not_a_dir").unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());
    assert!(manifest_path.exists());

    // 3. hold missing and dst is a directory with wrong inode (and no merge receipt) -> fails.
    fs::remove_file(&dst).unwrap();
    fs::create_dir_all(&dst).unwrap();
    let dst_meta = fs::symlink_metadata(&dst).unwrap();
    let m3 = CommitManifest {
        ops: vec![ManifestOp::PlaceDir {
            hold: missing_hold,
            hold_dev: dst_meta.dev(),
            hold_ino: dst_meta.ino().wrapping_add(12345),
            dst,
        }],
        metadata: vec![],
    };
    save_manifest(&manifest_path, &m3).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());
    assert!(manifest_path.exists());

    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_swap_and_merge_dir_roll_forward_resume_verified() {
    // Part A: swap1 <-> swap2 interrupted after Evacuate(swap1->h1), Evacuate(swap2->h2),
    //         and Place(h1->swap2) completed, leaving only Place(h2->swap1).
    let backend = temp_dir("swap_resume");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let redirects_dir = staging_dir.join("redirects");
    fs::create_dir_all(&redirects_dir).unwrap();

    fs::create_dir_all(backend.join("swap2")).unwrap();
    fs::write(backend.join("swap2").join("from_1.txt"), b"one").unwrap();
    let swap2_meta = fs::symlink_metadata(backend.join("swap2")).unwrap();

    let h2 = redirects_dir.join("200");
    fs::create_dir_all(&h2).unwrap();
    fs::write(h2.join("from_2.txt"), b"two").unwrap();
    let h2_meta = fs::symlink_metadata(&h2).unwrap();

    let manifest = CommitManifest {
        ops: vec![
            ManifestOp::EvacuateDir {
                src: backend.join("swap1"),
                expected_dev: swap2_meta.dev(),
                expected_ino: swap2_meta.ino(),
                hold: redirects_dir.join("100"),
            },
            ManifestOp::EvacuateDir {
                src: backend.join("swap2"),
                expected_dev: h2_meta.dev(),
                expected_ino: h2_meta.ino(),
                hold: h2.clone(),
            },
            ManifestOp::PlaceDir {
                hold: redirects_dir.join("100"),
                hold_dev: swap2_meta.dev(),
                hold_ino: swap2_meta.ino(),
                dst: backend.join("swap2"),
            },
            ManifestOp::PlaceDir {
                hold: h2,
                hold_dev: h2_meta.dev(),
                hold_ino: h2_meta.ino(),
                dst: backend.join("swap1"),
            },
        ],
        metadata: vec![],
    };
    save_manifest(&staging_dir.join(MANIFEST_FILE), &manifest).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert_eq!(fs::read(backend.join("swap1").join("from_2.txt")).unwrap(), b"two");
    assert_eq!(fs::read(backend.join("swap2").join("from_1.txt")).unwrap(), b"one");
    assert!(!staging_dir.exists());
    let _ = fs::remove_dir_all(&backend);

    // Part B: merge PlaceDir completes and writes its merge receipt, allowing resume even after hold is gone.
    let m_backend = temp_dir("merge_receipt_resume");
    let m_staging = m_backend.join(STAGING_DIR_NAME);
    let m_redirects = m_staging.join("redirects");
    fs::create_dir_all(&m_redirects).unwrap();

    let hold = m_redirects.join("300");
    fs::create_dir_all(&hold).unwrap();
    fs::write(hold.join("merged_child.txt"), b"child").unwrap();
    let hold_meta = fs::symlink_metadata(&hold).unwrap();

    let dst = m_backend.join("existing_dir");
    fs::create_dir_all(&dst).unwrap();
    fs::write(dst.join("keep.txt"), b"keep").unwrap();

    let staged_tail = m_staging.join("layer_f").join("999");
    fs::create_dir_all(staged_tail.parent().unwrap()).unwrap();
    fs::write(&staged_tail, b"missing_so_fail_after_merge").unwrap();

    let merge_manifest = CommitManifest {
        ops: vec![
            ManifestOp::PlaceDir {
                hold: hold.clone(),
                hold_dev: hold_meta.dev(),
                hold_ino: hold_meta.ino(),
                dst: dst.clone(),
            },
            // Fails after PlaceDir has completed its merge (simulated missing staged file with bad dst).
            ManifestOp::InstallFile {
                staged: m_staging.join("layer_f").join("does_not_exist"),
                staged_dev: 1,
                staged_ino: 2,
                dst: m_backend.join("never_installed.txt"),
                backup: None,
            },
        ],
        metadata: vec![],
    };
    save_manifest(&m_staging.join(MANIFEST_FILE), &merge_manifest).unwrap();
    assert!(resume_interrupted_flush(m_backend.to_str().unwrap()).is_err());
    assert!(!hold.exists());
    assert_eq!(fs::read(dst.join("merged_child.txt")).unwrap(), b"child");

    // Once the trailing op is valid, re-running resume accepts the completed merge via its receipt.
    let fixed_manifest = CommitManifest {
        ops: vec![merge_manifest.ops.into_iter().next().unwrap()],
        metadata: vec![],
    };
    save_manifest(&m_staging.join(MANIFEST_FILE), &fixed_manifest).unwrap();
    assert!(resume_interrupted_flush(m_backend.to_str().unwrap()).unwrap());
    assert!(!m_staging.exists());
    assert_eq!(fs::read(dst.join("keep.txt")).unwrap(), b"keep");
    assert_eq!(fs::read(dst.join("merged_child.txt")).unwrap(), b"child");
    let _ = fs::remove_dir_all(&m_backend);
}

#[test]
fn test_backup_delete_and_install_file_reject_inconsistent_state() {
    let backend = temp_dir("inconsistent_ops");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let backup_dir = staging_dir.join("backup");
    fs::create_dir_all(&backup_dir).unwrap();
    let manifest_path = staging_dir.join(MANIFEST_FILE);

    // 1. BackupDelete fails when both target and backup are missing.
    let m1 = CommitManifest {
        ops: vec![ManifestOp::BackupDelete {
            target: backend.join("gone.txt"),
            expected_dev: 1,
            expected_ino: 2,
            backup: backup_dir.join("del_0"),
        }],
        metadata: vec![],
    };
    save_manifest(&manifest_path, &m1).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());

    // 2. BackupDelete fails when backup exists with wrong inode.
    fs::write(backup_dir.join("del_wrong"), b"wrong").unwrap();
    let wrong_meta = fs::symlink_metadata(backup_dir.join("del_wrong")).unwrap();
    let m2 = CommitManifest {
        ops: vec![ManifestOp::BackupDelete {
            target: backend.join("gone.txt"),
            expected_dev: wrong_meta.dev(),
            expected_ino: wrong_meta.ino().wrapping_add(1),
            backup: backup_dir.join("del_wrong"),
        }],
        metadata: vec![],
    };
    save_manifest(&manifest_path, &m2).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());

    // 3. InstallFile refuses to overwrite an un-backed-up dst if bak already exists.
    let staged = staging_dir.join("layer_f").join("50");
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    fs::write(&staged, b"new_data").unwrap();
    let s_meta = fs::symlink_metadata(&staged).unwrap();
    let dst = backend.join("live.txt");
    fs::write(&dst, b"precious_live").unwrap();
    let colliding_bak = backup_dir.join("rep_0");
    fs::write(&colliding_bak, b"occupied_bak").unwrap();

    let m3 = CommitManifest {
        ops: vec![ManifestOp::InstallFile {
            staged,
            staged_dev: s_meta.dev(),
            staged_ino: s_meta.ino(),
            dst: dst.clone(),
            backup: Some(colliding_bak),
        }],
        metadata: vec![],
    };
    save_manifest(&manifest_path, &m3).unwrap();
    assert!(resume_interrupted_flush(backend.to_str().unwrap()).is_err());
    assert_eq!(fs::read(&dst).unwrap(), b"precious_live");

    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_resume_interrupted_mid_directory_merge() {
    let backend = temp_dir("mid_merge_resume");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let redirects_dir = staging_dir.join("redirects");
    fs::create_dir_all(&redirects_dir).unwrap();

    // Simulate a merge interrupted mid-way (before write_merge_receipt / remove_dir(hold)):
    // - src_dir (with inode hold_ino) was evacuated to hold, some children already moved to dst,
    //   and nested children remain inside hold.
    let hold = redirects_dir.join("400");
    fs::create_dir_all(hold.join("sub").join("deep")).unwrap();
    fs::write(hold.join("remaining_root.txt"), b"rem_root").unwrap();
    fs::write(hold.join("sub").join("remaining_sub.txt"), b"rem_sub").unwrap();
    fs::write(hold.join("sub").join("deep").join("leaf.txt"), b"rem_leaf").unwrap();
    let hold_meta = fs::symlink_metadata(&hold).unwrap();

    let dst = backend.join("target_dir");
    fs::create_dir_all(dst.join("sub")).unwrap();
    fs::write(dst.join("preexisting.txt"), b"orig_root").unwrap();
    fs::write(dst.join("sub").join("preexisting_sub.txt"), b"orig_sub").unwrap();
    // Already moved from hold before interruption:
    fs::write(dst.join("already_moved.txt"), b"moved_root").unwrap();
    fs::write(dst.join("sub").join("already_moved_sub.txt"), b"moved_sub").unwrap();

    let manifest = CommitManifest {
        ops: vec![
            ManifestOp::EvacuateDir {
                src: backend.join("old_dir"),
                expected_dev: hold_meta.dev(),
                expected_ino: hold_meta.ino(),
                hold: hold.clone(),
            },
            ManifestOp::PlaceDir {
                hold,
                hold_dev: hold_meta.dev(),
                hold_ino: hold_meta.ino(),
                dst: dst.clone(),
            },
        ],
        metadata: vec![],
    };
    save_manifest(&staging_dir.join(MANIFEST_FILE), &manifest).unwrap();

    assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert!(!staging_dir.exists());
    assert_eq!(fs::read(dst.join("preexisting.txt")).unwrap(), b"orig_root");
    assert_eq!(fs::read(dst.join("sub").join("preexisting_sub.txt")).unwrap(), b"orig_sub");
    assert_eq!(fs::read(dst.join("already_moved.txt")).unwrap(), b"moved_root");
    assert_eq!(fs::read(dst.join("sub").join("already_moved_sub.txt")).unwrap(), b"moved_sub");
    assert_eq!(fs::read(dst.join("remaining_root.txt")).unwrap(), b"rem_root");
    assert_eq!(fs::read(dst.join("sub").join("remaining_sub.txt")).unwrap(), b"rem_sub");
    assert_eq!(fs::read(dst.join("sub").join("deep").join("leaf.txt")).unwrap(), b"rem_leaf");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_resume_interrupted_replace_and_delete_after_backup() {
    let backend = temp_dir("replace_delete_after_bak");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    let backup_dir = staging_dir.join("backup");
    let staged_dir = staging_dir.join("layer_f");
    fs::create_dir_all(&backup_dir).unwrap();
    fs::create_dir_all(&staged_dir).unwrap();

    // 1. Delete after backup: del_after.txt already moved to backup/del_0 (target missing).
    fs::write(backup_dir.join("del_0"), b"deleted_body").unwrap();
    let del0_meta = fs::symlink_metadata(backup_dir.join("del_0")).unwrap();

    // 2. Delete before backup: del_pending.txt still live at backend path (backup missing).
    fs::write(backend.join("del_pending.txt"), b"pending_del").unwrap();
    let del_pend_meta = fs::symlink_metadata(backend.join("del_pending.txt")).unwrap();

    // 3. Replace after backup (before install): old dst moved to backup/rep_0, dst missing, staged present.
    fs::write(backup_dir.join("rep_0"), b"old_v1").unwrap();
    let staged_mid = staged_dir.join("10");
    fs::write(&staged_mid, b"new_v2").unwrap();
    let mid_meta = fs::symlink_metadata(&staged_mid).unwrap();

    // 4. Replace after install: old dst in backup/rep_1, staged already moved to dst (staged missing).
    fs::write(backup_dir.join("rep_1"), b"old_a1").unwrap();
    let installed_dst = backend.join("already_replaced.txt");
    fs::write(&installed_dst, b"new_a2").unwrap();
    let inst_meta = fs::symlink_metadata(&installed_dst).unwrap();

    let manifest = CommitManifest {
        ops: vec![
            ManifestOp::BackupDelete {
                target: backend.join("del_after.txt"),
                expected_dev: del0_meta.dev(),
                expected_ino: del0_meta.ino(),
                backup: backup_dir.join("del_0"),
            },
            ManifestOp::BackupDelete {
                target: backend.join("del_pending.txt"),
                expected_dev: del_pend_meta.dev(),
                expected_ino: del_pend_meta.ino(),
                backup: backup_dir.join("del_1"),
            },
            ManifestOp::InstallFile {
                staged: staged_mid,
                staged_dev: mid_meta.dev(),
                staged_ino: mid_meta.ino(),
                dst: backend.join("mid_replace.txt"),
                backup: Some(backup_dir.join("rep_0")),
            },
            ManifestOp::InstallFile {
                staged: staged_dir.join("11"),
                staged_dev: inst_meta.dev(),
                staged_ino: inst_meta.ino(),
                dst: installed_dst.clone(),
                backup: Some(backup_dir.join("rep_1")),
            },
        ],
        metadata: vec![],
    };
    save_manifest(&staging_dir.join(MANIFEST_FILE), &manifest).unwrap();

    assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert!(!staging_dir.exists());
    assert!(!backend.join("del_after.txt").exists());
    assert!(!backend.join("del_pending.txt").exists());
    assert_eq!(fs::read(backend.join("mid_replace.txt")).unwrap(), b"new_v2");
    assert_eq!(fs::read(&installed_dst).unwrap(), b"new_a2");
    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_resume_interrupted_dir_swap_at_all_stages() {
    // Stage 1: only swap1 evacuated (h1 exists), swap2 still at live path (h2 missing).
    {
        let backend = temp_dir("swap_stage1");
        let staging_dir = backend.join(STAGING_DIR_NAME);
        let redirects_dir = staging_dir.join("redirects");
        fs::create_dir_all(&redirects_dir).unwrap();

        let h1 = redirects_dir.join("1");
        fs::create_dir_all(&h1).unwrap();
        fs::write(h1.join("f.txt"), b"from_1").unwrap();
        let h1_meta = fs::symlink_metadata(&h1).unwrap();

        let s2 = backend.join("swap2");
        fs::create_dir_all(&s2).unwrap();
        fs::write(s2.join("f.txt"), b"from_2").unwrap();
        let s2_meta = fs::symlink_metadata(&s2).unwrap();

        let h2 = redirects_dir.join("2");
        let m = CommitManifest {
            ops: vec![
                ManifestOp::EvacuateDir {
                    src: backend.join("swap1"),
                    expected_dev: h1_meta.dev(),
                    expected_ino: h1_meta.ino(),
                    hold: h1.clone(),
                },
                ManifestOp::EvacuateDir {
                    src: s2.clone(),
                    expected_dev: s2_meta.dev(),
                    expected_ino: s2_meta.ino(),
                    hold: h2.clone(),
                },
                ManifestOp::PlaceDir {
                    hold: h1,
                    hold_dev: h1_meta.dev(),
                    hold_ino: h1_meta.ino(),
                    dst: s2,
                },
                ManifestOp::PlaceDir {
                    hold: h2,
                    hold_dev: s2_meta.dev(),
                    hold_ino: s2_meta.ino(),
                    dst: backend.join("swap1"),
                },
            ],
            metadata: vec![],
        };
        save_manifest(&staging_dir.join(MANIFEST_FILE), &m).unwrap();
        assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
        assert_eq!(fs::read(backend.join("swap1").join("f.txt")).unwrap(), b"from_2");
        assert_eq!(fs::read(backend.join("swap2").join("f.txt")).unwrap(), b"from_1");
        assert!(!staging_dir.exists());
        let _ = fs::remove_dir_all(&backend);
    }

    // Stage 2: both evacuated (h1 and h2 exist), neither placed yet.
    {
        let backend = temp_dir("swap_stage2");
        let staging_dir = backend.join(STAGING_DIR_NAME);
        let redirects_dir = staging_dir.join("redirects");
        fs::create_dir_all(&redirects_dir).unwrap();

        let h1 = redirects_dir.join("1");
        fs::create_dir_all(&h1).unwrap();
        fs::write(h1.join("f.txt"), b"from_1").unwrap();
        let h1_meta = fs::symlink_metadata(&h1).unwrap();

        let h2 = redirects_dir.join("2");
        fs::create_dir_all(&h2).unwrap();
        fs::write(h2.join("f.txt"), b"from_2").unwrap();
        let h2_meta = fs::symlink_metadata(&h2).unwrap();

        let m = CommitManifest {
            ops: vec![
                ManifestOp::EvacuateDir {
                    src: backend.join("swap1"),
                    expected_dev: h1_meta.dev(),
                    expected_ino: h1_meta.ino(),
                    hold: h1.clone(),
                },
                ManifestOp::EvacuateDir {
                    src: backend.join("swap2"),
                    expected_dev: h2_meta.dev(),
                    expected_ino: h2_meta.ino(),
                    hold: h2.clone(),
                },
                ManifestOp::PlaceDir {
                    hold: h1,
                    hold_dev: h1_meta.dev(),
                    hold_ino: h1_meta.ino(),
                    dst: backend.join("swap2"),
                },
                ManifestOp::PlaceDir {
                    hold: h2,
                    hold_dev: h2_meta.dev(),
                    hold_ino: h2_meta.ino(),
                    dst: backend.join("swap1"),
                },
            ],
            metadata: vec![],
        };
        save_manifest(&staging_dir.join(MANIFEST_FILE), &m).unwrap();
        assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
        assert_eq!(fs::read(backend.join("swap1").join("f.txt")).unwrap(), b"from_2");
        assert_eq!(fs::read(backend.join("swap2").join("f.txt")).unwrap(), b"from_1");
        assert!(!staging_dir.exists());
        let _ = fs::remove_dir_all(&backend);
    }

    // Stage 3: both swaps already placed (both hold paths missing, dsts swapped), interrupted before trailing file install.
    {
        let backend = temp_dir("swap_stage3");
        let staging_dir = backend.join(STAGING_DIR_NAME);
        let redirects_dir = staging_dir.join("redirects");
        let staged_dir = staging_dir.join("layer_f");
        fs::create_dir_all(&redirects_dir).unwrap();
        fs::create_dir_all(&staged_dir).unwrap();

        fs::create_dir_all(backend.join("swap1")).unwrap();
        fs::write(backend.join("swap1").join("f.txt"), b"from_2").unwrap();
        let swap1_meta = fs::symlink_metadata(backend.join("swap1")).unwrap();

        fs::create_dir_all(backend.join("swap2")).unwrap();
        fs::write(backend.join("swap2").join("f.txt"), b"from_1").unwrap();
        let swap2_meta = fs::symlink_metadata(backend.join("swap2")).unwrap();

        let tail = staged_dir.join("77");
        fs::write(&tail, b"tail_file").unwrap();
        let tail_meta = fs::symlink_metadata(&tail).unwrap();

        let h1 = redirects_dir.join("1");
        let h2 = redirects_dir.join("2");
        let m = CommitManifest {
            ops: vec![
                ManifestOp::EvacuateDir {
                    src: backend.join("swap1"),
                    expected_dev: swap2_meta.dev(),
                    expected_ino: swap2_meta.ino(),
                    hold: h1.clone(),
                },
                ManifestOp::EvacuateDir {
                    src: backend.join("swap2"),
                    expected_dev: swap1_meta.dev(),
                    expected_ino: swap1_meta.ino(),
                    hold: h2.clone(),
                },
                ManifestOp::PlaceDir {
                    hold: h1,
                    hold_dev: swap2_meta.dev(),
                    hold_ino: swap2_meta.ino(),
                    dst: backend.join("swap2"),
                },
                ManifestOp::PlaceDir {
                    hold: h2,
                    hold_dev: swap1_meta.dev(),
                    hold_ino: swap1_meta.ino(),
                    dst: backend.join("swap1"),
                },
                ManifestOp::InstallFile {
                    staged: tail,
                    staged_dev: tail_meta.dev(),
                    staged_ino: tail_meta.ino(),
                    dst: backend.join("tail.txt"),
                    backup: None,
                },
            ],
            metadata: vec![],
        };
        save_manifest(&staging_dir.join(MANIFEST_FILE), &m).unwrap();
        assert!(resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
        assert_eq!(fs::read(backend.join("swap1").join("f.txt")).unwrap(), b"from_2");
        assert_eq!(fs::read(backend.join("swap2").join("f.txt")).unwrap(), b"from_1");
        assert_eq!(fs::read(backend.join("tail.txt")).unwrap(), b"tail_file");
        assert!(!staging_dir.exists());
        let _ = fs::remove_dir_all(&backend);
    }
}

#[test]
fn test_atomic_manifest_save_and_interrupted_step4_cleanup() {
    // 1. Interrupted Step 4 (or Step 1/2): owned staging dir without commit_manifest.json
    //    is cleaned up safely while returning Ok(false).
    let backend = temp_dir("interrupted_step4");
    let staging_dir = backend.join(STAGING_DIR_NAME);
    fs::create_dir_all(staging_dir.join("backup")).unwrap();
    fs::write(staging_dir.join("backup").join("del_0"), b"leftover").unwrap();
    fs::write(staging_dir.join(OWNED_MARKER), b"").unwrap();
    // Simulate a stray .tmp from an interrupted atomic save_manifest before Step 3 started:
    let manifest_path = staging_dir.join(MANIFEST_FILE);
    save_manifest(&manifest_path, &CommitManifest { ops: vec![], metadata: vec![] }).unwrap();
    assert!(!staging_dir.join("commit_manifest.json.tmp").exists());
    // Now simulate Step 4 removing commit_manifest.json first, then crashing mid-remove_dir_all:
    fs::remove_file(&manifest_path).unwrap();

    assert!(!resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert!(!staging_dir.exists());

    // 2. Unowned .mantle_staging without marker/manifest must remain untouched on resume.
    fs::create_dir_all(&staging_dir).unwrap();
    fs::write(staging_dir.join("user_data.txt"), b"keep").unwrap();
    assert!(!resume_interrupted_flush(backend.to_str().unwrap()).unwrap());
    assert_eq!(fs::read(staging_dir.join("user_data.txt")).unwrap(), b"keep");

    let _ = fs::remove_dir_all(&backend);
}

#[test]
fn test_resume_flush_live_clears_overlay_and_rescans_layer_m() {
    let backend = temp_dir("resume_live");
    fs::create_dir_all(backend.join("src_dir")).unwrap();
    fs::write(backend.join("src_dir").join("ok.txt"), b"ok_src").unwrap();
    fs::write(backend.join("src_dir").join("dup.txt"), b"from_src").unwrap();
    fs::create_dir_all(backend.join("dst_dir")).unwrap();
    fs::write(backend.join("dst_dir").join("dup.txt"), b"from_dst").unwrap();
    let (layer_m, overlay, lock) = setup_state(&backend);

    // Nothing pending yet -> NothingToResume.
    assert_eq!(
        resume_flush_live(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        ResumeOutcome::NothingToResume
    );

    let src_ino = layer_m.read().lookup_ino(ROOT_INODE, OsStr::new("src_dir")).unwrap();
    redirect_dir(&overlay, src_ino, ROOT_INODE, "dst_dir");

    // Step 3 fails on merge collision; manifest + overlay are preserved.
    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Failed
    );
    assert!(overlay.layer_d.read().directory_redirects.contains_key(&src_ino));
    assert_eq!(
        resume_flush_live(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        ResumeOutcome::Failed
    );

    // Resolve the collision on backend and call live resume without restarting.
    fs::remove_file(backend.join("dst_dir").join("dup.txt")).unwrap();
    assert_eq!(
        resume_flush_live(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        ResumeOutcome::Resumed
    );
    assert!(overlay.layer_d.read().directory_redirects.is_empty());
    assert!(overlay.layer_f.read().inodes.is_empty());
    assert!(overlay.layer_t.read().tombstoned_inodes.is_empty());

    // LayerM was rescanned and reflects dst_dir/ok.txt and dst_dir/dup.txt.
    {
        let lm = layer_m.read();
        let dst_ino = lm.lookup_ino(ROOT_INODE, OsStr::new("dst_dir")).unwrap();
        assert!(lm.lookup_ino(dst_ino, OsStr::new("ok.txt")).is_some());
        assert!(lm.lookup_ino(dst_ino, OsStr::new("dup.txt")).is_some());
        assert!(lm.lookup_ino(ROOT_INODE, OsStr::new("src_dir")).is_none());
    }

    // Subsequent flush proceeds cleanly.
    assert_eq!(
        flush_to_backend(backend.to_str().unwrap(), &layer_m, &overlay, &lock),
        FlushOutcome::Committed
    );
    let _ = fs::remove_dir_all(&backend);
}
