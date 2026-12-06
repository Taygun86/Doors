use crate::desktop::save_config_and_create_desktop_entry;
use crate::detector::DoorsGameConfig;
use crate::disks::{format_size_si, real_user_home, statvfs_space, DiskInfo};
use crate::i18n::tr;
use serde::{Deserialize, Serialize};
use std::ffi::CString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use walkdir::WalkDir;

/// Safety margin required on target disk in addition to remaining bytes to copy (256 MB).
pub const FREE_SPACE_MARGIN_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingMove {
    pub slug: String,
    pub game_name: String,
    pub source_dir: PathBuf,
    pub temp_target_dir: PathBuf,
    pub final_target_dir: PathBuf,
    pub target_disk_label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MovePhase {
    Preparing,
    Copying,
    Verifying,
    Finalizing,
}

#[derive(Debug, Clone)]
pub struct MoveProgress {
    pub phase: MovePhase,
    pub fraction: f64,
    pub message: String,
}

#[derive(Debug)]
pub enum MoveOutcome {
    Completed(DoorsGameConfig),
    Cancelled,
}

pub fn pending_moves_file_path() -> PathBuf {
    real_user_home().join(".config/doors/pending_moves.json")
}

pub fn load_pending_moves() -> Vec<PendingMove> {
    load_pending_moves_from(&pending_moves_file_path())
}

fn load_pending_moves_from(path: &Path) -> Vec<PendingMove> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<PendingMove>>(&s).ok())
        .unwrap_or_default()
}

fn save_pending_moves_to(path: &Path, moves: &[PendingMove]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if moves.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    let json = serde_json::to_string_pretty(moves)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, json)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn upsert_pending_move_at(path: &Path, entry: &PendingMove) -> anyhow::Result<()> {
    let mut list = load_pending_moves_from(path);
    list.retain(|m| m.source_dir != entry.source_dir && m.temp_target_dir != entry.temp_target_dir);
    list.push(entry.clone());
    save_pending_moves_to(path, &list)
}

fn remove_pending_move_at(path: &Path, entry: &PendingMove) -> anyhow::Result<()> {
    let mut list = load_pending_moves_from(path);
    list.retain(|m| m.source_dir != entry.source_dir && m.temp_target_dir != entry.temp_target_dir);
    save_pending_moves_to(path, &list)
}

/// Remove only the incomplete temporary target directory and clear the pending move record.
/// Never touches `source_dir`.
pub fn cleanup_pending_move(entry: &PendingMove) -> anyhow::Result<()> {
    cleanup_pending_move_at(&pending_moves_file_path(), entry)
}

fn cleanup_pending_move_at(state_path: &Path, entry: &PendingMove) -> anyhow::Result<()> {
    if entry.temp_target_dir.exists() && entry.temp_target_dir != entry.source_dir {
        fs::remove_dir_all(&entry.temp_target_dir)?;
    }
    remove_pending_move_at(state_path, entry)?;
    Ok(())
}

/// Build a `PendingMove` plan for moving `cfg` to `target_disk`.
pub fn plan_move(cfg: &DoorsGameConfig, target_disk: &DiskInfo) -> anyhow::Result<PendingMove> {
    let folder_name = cfg
        .container_dir
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(&cfg.slug);

    let final_target_dir = target_disk.doors_root.join(folder_name);
    if final_target_dir == cfg.container_dir {
        anyhow::bail!("Source and target directories are identical");
    }
    if final_target_dir.exists() {
        anyhow::bail!(
            "Target directory already exists: {}",
            final_target_dir.display()
        );
    }

    let temp_target_dir = target_disk
        .doors_root
        .join(format!(".{}.doors-moving", folder_name));

    Ok(PendingMove {
        slug: cfg.slug.clone(),
        game_name: cfg.name.clone(),
        source_dir: cfg.container_dir.clone(),
        temp_target_dir,
        final_target_dir,
        target_disk_label: target_disk.label.clone(),
    })
}

/// Find which disk in `disks` currently holds `container_dir`.
pub fn find_disk_index_for_container(container_dir: &Path, disks: &[DiskInfo]) -> Option<usize> {
    // 1. Direct prefix match against `doors_root`
    if let Some((idx, _)) = disks
        .iter()
        .enumerate()
        .filter(|(_, d)| container_dir.starts_with(&d.doors_root))
        .max_by_key(|(_, d)| d.doors_root.as_os_str().len())
    {
        return Some(idx);
    }

    // 2. Fallback: compare filesystem device id (`st_dev`)
    let src_dev = fs::metadata(container_dir).ok()?.dev();
    for (idx, disk) in disks.iter().enumerate() {
        let probe = if disk.doors_root.exists() {
            disk.doors_root.as_path()
        } else if let Some(parent) = disk.doors_root.parent() {
            parent
        } else {
            continue;
        };
        if let Ok(meta) = fs::metadata(probe) {
            if meta.dev() == src_dev {
                return Some(idx);
            }
        }
    }

    None
}

/// Calculate total regular file bytes and item count (files + symlinks) without following symlinks.
pub fn calculate_dir_size_and_count(dir: &Path) -> (u64, usize) {
    let mut total_bytes: u64 = 0;
    let mut item_count: usize = 0;

    for entry in WalkDir::new(dir).follow_links(false).into_iter().flatten() {
        if entry.path() == dir {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(dir) else {
            continue;
        };
        if rel == Path::new("doors.json") {
            continue;
        }
        if let Ok(meta) = fs::symlink_metadata(entry.path()) {
            let ft = meta.file_type();
            if ft.is_file() {
                total_bytes = total_bytes.saturating_add(meta.len());
                item_count += 1;
            } else if ft.is_symlink() {
                item_count += 1;
            }
        }
    }

    (total_bytes, item_count)
}

/// Calculate how many bytes still need to be written when resuming into `temp_target_dir`.
fn calculate_remaining_bytes(source_dir: &Path, temp_target_dir: &Path) -> u64 {
    let mut remaining: u64 = 0;
    for entry in WalkDir::new(source_dir)
        .follow_links(false)
        .into_iter()
        .flatten()
    {
        if entry.path() == source_dir {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(source_dir) else {
            continue;
        };
        if rel == Path::new("doors.json") {
            continue;
        }
        let Ok(src_meta) = fs::symlink_metadata(entry.path()) else {
            continue;
        };
        if !src_meta.file_type().is_file() {
            continue;
        }
        let dst = temp_target_dir.join(rel);
        if is_file_already_synced(&src_meta, &dst) {
            continue;
        }
        remaining = remaining.saturating_add(src_meta.len());
    }
    remaining
}

fn is_file_already_synced(src_meta: &fs::Metadata, dst_path: &Path) -> bool {
    let Ok(dst_meta) = fs::symlink_metadata(dst_path) else {
        return false;
    };
    dst_meta.file_type().is_file()
        && dst_meta.len() == src_meta.len()
        && dst_meta.mtime() == src_meta.mtime()
}

fn set_file_mtime(path: &Path, mtime_sec: i64, mtime_nsec: i64) {
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return;
    };
    let times = [
        libc::timespec {
            tv_sec: mtime_sec,
            tv_nsec: mtime_nsec,
        },
        libc::timespec {
            tv_sec: mtime_sec,
            tv_nsec: mtime_nsec,
        },
    ];
    unsafe {
        libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0);
    }
}

/// Check if both source directory and target disk mount exist and are accessible.
pub fn are_move_endpoints_available(entry: &PendingMove) -> bool {
    if !entry.source_dir.is_dir() {
        return false;
    }
    // Check target's parent (e.g. `<mount>/Doors` or `<mount>`)
    if let Some(doors_root) = entry.final_target_dir.parent() {
        if doors_root.is_dir() {
            return true;
        }
        if let Some(mount_root) = doors_root.parent() {
            return mount_root.is_dir();
        }
    }
    false
}

/// Execute (or resume) a disk move safely:
/// 1. Persist `PendingMove` state.
/// 2. Check free space on target disk.
/// 3. Copy files/directories/symlinks into `temp_target_dir` (skipping already-synced files on resume).
/// 4. Verify every file size, directory, and symlink target against `source_dir`.
/// 5. Write updated `doors.json` into `temp_target_dir`, atomically rename to `final_target_dir`,
///    update `.desktop` entries, delete `source_dir`, and clear `PendingMove`.
pub fn execute_move<F>(
    entry: &PendingMove,
    cancel_flag: Arc<AtomicBool>,
    on_progress: F,
) -> anyhow::Result<MoveOutcome>
where
    F: Fn(MoveProgress),
{
    execute_move_internal(
        entry,
        &pending_moves_file_path(),
        true,
        cancel_flag,
        on_progress,
    )
}

fn execute_move_internal<F>(
    entry: &PendingMove,
    state_path: &Path,
    update_desktop: bool,
    cancel_flag: Arc<AtomicBool>,
    on_progress: F,
) -> anyhow::Result<MoveOutcome>
where
    F: Fn(MoveProgress),
{
    if !entry.source_dir.is_dir() {
        anyhow::bail!(
            "Source game directory not found: {}",
            entry.source_dir.display()
        );
    }
    if entry.final_target_dir.exists() {
        anyhow::bail!(
            "Target directory already exists: {}",
            entry.final_target_dir.display()
        );
    }

    on_progress(MoveProgress {
        phase: MovePhase::Preparing,
        fraction: 0.0,
        message: tr("Calculating game size..."),
    });

    // Ensure target `<disk>/Doors` exists before checking statvfs
    if let Some(target_parent) = entry.temp_target_dir.parent() {
        fs::create_dir_all(target_parent)?;
    }

    let (total_bytes, total_items) = calculate_dir_size_and_count(&entry.source_dir);
    let remaining_bytes = calculate_remaining_bytes(&entry.source_dir, &entry.temp_target_dir);

    // Verify target disk has enough free space
    if let Some(target_parent) = entry.temp_target_dir.parent() {
        if let Some((free_bytes, _)) = statvfs_space(target_parent) {
            let needed = remaining_bytes.saturating_add(FREE_SPACE_MARGIN_BYTES);
            if free_bytes < needed {
                anyhow::bail!(
                    "{} ({}: {}, {}: {})",
                    tr("Not enough free space on the selected disk."),
                    tr("Required"),
                    format_size_si(needed),
                    tr("Available"),
                    format_size_si(free_bytes)
                );
            }
        }
    }

    // Record pending move BEFORE touching target directory
    upsert_pending_move_at(state_path, entry)?;
    fs::create_dir_all(&entry.temp_target_dir)?;

    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(MoveOutcome::Cancelled);
    }

    // Phase 1: Copy / Resume (0.02 -> 0.85)
    let mut copied_bytes: u64 = 0;
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let copying_label = tr("Copying files...");

    for walk_entry in WalkDir::new(&entry.source_dir).follow_links(false) {
        if cancel_flag.load(Ordering::Relaxed) {
            return Ok(MoveOutcome::Cancelled);
        }

        let walk_entry = walk_entry?;
        let src_path = walk_entry.path();
        if src_path == entry.source_dir {
            continue;
        }
        let rel = src_path.strip_prefix(&entry.source_dir)?;
        if rel == Path::new("doors.json") {
            continue;
        }
        let dst_path = entry.temp_target_dir.join(rel);
        let src_meta = fs::symlink_metadata(src_path)?;
        let ft = src_meta.file_type();

        if ft.is_dir() {
            fs::create_dir_all(&dst_path)?;
            let _ = fs::set_permissions(&dst_path, src_meta.permissions());
            continue;
        }

        if let Some(parent) = dst_path.parent() {
            fs::create_dir_all(parent)?;
        }

        if ft.is_symlink() {
            let link_target = fs::read_link(src_path)?;
            let already_same = fs::symlink_metadata(&dst_path)
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false)
                && fs::read_link(&dst_path)
                    .map(|t| t == link_target)
                    .unwrap_or(false);
            if !already_same {
                if fs::symlink_metadata(&dst_path).is_ok() {
                    let _ = fs::remove_file(&dst_path);
                }
                std::os::unix::fs::symlink(&link_target, &dst_path)?;
            }
            continue;
        }

        if ft.is_file() {
            if is_file_already_synced(&src_meta, &dst_path) {
                copied_bytes = copied_bytes.saturating_add(src_meta.len());
                if total_bytes > 0 {
                    let ratio = (copied_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0);
                    on_progress(MoveProgress {
                        phase: MovePhase::Copying,
                        fraction: 0.02 + ratio * 0.83,
                        message: format!(
                            "{} {} / {}",
                            copying_label,
                            format_size_si(copied_bytes),
                            format_size_si(total_bytes)
                        ),
                    });
                }
                continue;
            }

            if fs::symlink_metadata(&dst_path).is_ok() {
                let _ = fs::remove_file(&dst_path);
            }

            let mut reader = File::open(src_path)?;
            let mut writer = File::create(&dst_path)?;
            loop {
                if cancel_flag.load(Ordering::Relaxed) {
                    drop(writer);
                    // Remove partial file so it won't linger half-written
                    let _ = fs::remove_file(&dst_path);
                    return Ok(MoveOutcome::Cancelled);
                }
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n])?;
                copied_bytes = copied_bytes.saturating_add(n as u64);

                if total_bytes > 0 {
                    let ratio = (copied_bytes as f64 / total_bytes as f64).clamp(0.0, 1.0);
                    on_progress(MoveProgress {
                        phase: MovePhase::Copying,
                        fraction: 0.02 + ratio * 0.83,
                        message: format!(
                            "{} {} / {}",
                            copying_label,
                            format_size_si(copied_bytes),
                            format_size_si(total_bytes)
                        ),
                    });
                }
            }
            writer.flush()?;
            drop(writer);

            let _ = fs::set_permissions(&dst_path, src_meta.permissions());
            set_file_mtime(&dst_path, src_meta.mtime(), src_meta.mtime_nsec());
        }
    }

    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(MoveOutcome::Cancelled);
    }

    // Phase 2: Verify every file, directory, and symlink (0.85 -> 0.95)
    on_progress(MoveProgress {
        phase: MovePhase::Verifying,
        fraction: 0.86,
        message: tr("Verifying copied files..."),
    });
    verify_copied_tree(&entry.source_dir, &entry.temp_target_dir, total_items)?;

    if cancel_flag.load(Ordering::Relaxed) {
        return Ok(MoveOutcome::Cancelled);
    }

    // Phase 3: Commit — write updated doors.json, atomic rename, update shortcuts, remove source
    on_progress(MoveProgress {
        phase: MovePhase::Finalizing,
        fraction: 0.95,
        message: tr("Finalizing and cleaning up old files..."),
    });

    let src_cfg_path = entry.source_dir.join("doors.json");
    let cfg_str = fs::read_to_string(&src_cfg_path)?;
    let mut updated_cfg: DoorsGameConfig = serde_json::from_str(&cfg_str)?;
    rewrite_config_paths(&mut updated_cfg, &entry.source_dir, &entry.final_target_dir);

    // Write updated doors.json inside temp_target_dir before atomic rename
    let temp_cfg_path = entry.temp_target_dir.join("doors.json");
    fs::write(&temp_cfg_path, serde_json::to_string_pretty(&updated_cfg)?)?;

    // Atomic rename on the same filesystem
    fs::rename(&entry.temp_target_dir, &entry.final_target_dir)?;

    // Update desktop entries to point to the new location
    if update_desktop {
        let _ = save_config_and_create_desktop_entry(&updated_cfg);
    }

    // Only now delete the original game directory
    fs::remove_dir_all(&entry.source_dir)?;

    // Clear pending move record
    remove_pending_move_at(state_path, entry)?;

    on_progress(MoveProgress {
        phase: MovePhase::Finalizing,
        fraction: 1.0,
        message: tr("Move complete!"),
    });

    Ok(MoveOutcome::Completed(updated_cfg))
}

fn verify_copied_tree(
    source_dir: &Path,
    target_dir: &Path,
    expected_items: usize,
) -> anyhow::Result<()> {
    let mut verified_items: usize = 0;

    for walk_entry in WalkDir::new(source_dir).follow_links(false) {
        let walk_entry = walk_entry?;
        let src_path = walk_entry.path();
        if src_path == source_dir {
            continue;
        }
        let rel = src_path.strip_prefix(source_dir)?;
        if rel == Path::new("doors.json") {
            continue;
        }
        let dst_path = target_dir.join(rel);
        let src_meta = fs::symlink_metadata(src_path)?;
        let dst_meta = fs::symlink_metadata(&dst_path).map_err(|_| {
            anyhow::anyhow!("Verification failed: missing {}", rel.display())
        })?;

        let src_ft = src_meta.file_type();
        let dst_ft = dst_meta.file_type();

        if src_ft.is_dir() {
            if !dst_ft.is_dir() {
                anyhow::bail!("Verification failed: expected directory {}", rel.display());
            }
        } else if src_ft.is_symlink() {
            if !dst_ft.is_symlink() {
                anyhow::bail!("Verification failed: expected symlink {}", rel.display());
            }
            let src_link = fs::read_link(src_path)?;
            let dst_link = fs::read_link(&dst_path)?;
            if src_link != dst_link {
                anyhow::bail!(
                    "Verification failed: symlink target mismatch for {}",
                    rel.display()
                );
            }
            verified_items += 1;
        } else if src_ft.is_file() {
            if !dst_ft.is_file() || src_meta.len() != dst_meta.len() {
                anyhow::bail!(
                    "Verification failed: size mismatch for {} ({} vs {})",
                    rel.display(),
                    src_meta.len(),
                    dst_meta.len()
                );
            }
            verified_items += 1;
        }
    }

    if verified_items != expected_items {
        anyhow::bail!(
            "Verification failed: item count mismatch ({} vs {})",
            verified_items,
            expected_items
        );
    }

    Ok(())
}

pub fn rewrite_config_paths(
    cfg: &mut DoorsGameConfig,
    old_container_dir: &Path,
    new_container_dir: &Path,
) {
    cfg.container_dir = new_container_dir.to_path_buf();
    if let Ok(rel_exe) = cfg.main_exe.strip_prefix(old_container_dir) {
        cfg.main_exe = new_container_dir.join(rel_exe);
    }
    if let Some(icon) = cfg.icon_png.clone() {
        if let Ok(rel_icon) = icon.strip_prefix(old_container_dir) {
            cfg.icon_png = Some(new_container_dir.join(rel_icon));
        }
    }
}

/// Recursively delete `dir` without following symlinks, reporting progress `(fraction, deleted, total)`.
pub fn delete_dir_with_progress<F>(dir: &Path, on_progress: F) -> anyhow::Result<()>
where
    F: Fn(f64, usize, usize),
{
    if !dir.exists() {
        on_progress(1.0, 0, 0);
        return Ok(());
    }

    on_progress(0.0, 0, 0);

    // Collect entries in bottom-up order (files & symlinks before their parent directories)
    let entries: Vec<(PathBuf, bool)> = WalkDir::new(dir)
        .follow_links(false)
        .contents_first(true)
        .into_iter()
        .flatten()
        .map(|e| {
            let is_dir = fs::symlink_metadata(e.path())
                .map(|m| m.file_type().is_dir())
                .unwrap_or(false);
            (e.into_path(), is_dir)
        })
        .collect();

    let total = entries.len().max(1);
    let mut deleted: usize = 0;

    for (path, is_dir) in entries {
        if is_dir {
            let _ = fs::remove_dir(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
        deleted += 1;

        if deleted % 32 == 0 || deleted == total {
            let frac = (deleted as f64 / total as f64).clamp(0.0, 1.0);
            on_progress(frac, deleted, total);
        }
    }

    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }

    on_progress(1.0, total, total);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detector::SyncMode;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_test_root(tag: &str) -> PathBuf {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("doors_mover_test_{}_{}", tag, ts));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_sample_game(root: &Path, folder: &str) -> DoorsGameConfig {
        let container = root.join("disk_a/Doors").join(folder);
        let game_dir = container.join("game");
        let pfx_dos = container.join("pfx/dosdevices");
        fs::create_dir_all(&game_dir).unwrap();
        fs::create_dir_all(&pfx_dos).unwrap();

        let exe = game_dir.join("App.exe");
        fs::write(&exe, vec![0x42u8; 4096]).unwrap();
        fs::write(game_dir.join("data.bin"), vec![0x11u8; 8192]).unwrap();
        let icon = container.join("icon.png");
        fs::write(&icon, vec![0x89u8; 256]).unwrap();

        // Wine-like symlinks (including z: -> / which MUST NOT be followed!)
        std::os::unix::fs::symlink("../drive_c", pfx_dos.join("c:")).unwrap();
        std::os::unix::fs::symlink("/", pfx_dos.join("z:")).unwrap();

        let cfg = DoorsGameConfig {
            name: "Sample Game".to_string(),
            slug: "sample-game".to_string(),
            container_dir: container.clone(),
            main_exe: exe,
            proton_name: "GE-Proton".to_string(),
            proton_dir: PathBuf::from("/tmp/proton"),
            icon_png: Some(icon),
            launch_args: String::new(),
            sync_mode: SyncMode::Fsync,
            wayland: false,
            hdr: false,
            gamemode: false,
            mangohud: false,
            gamescope: false,
            gamescope_width: 0,
            gamescope_height: 0,
            gamescope_fps: 0,
            gamescope_fullscreen: true,
            gamescope_use_display: false,
            discrete_gpu: true,
            nvapi: false,
            dlss_preset: String::new(),
            dlss_dlaa: false,
            dlss_indicator: false,
            fsr: false,
            fsr_strength: 2,
            fsr_mode: String::new(),
            fsr4: false,
            fsr4_rdna3: false,
            fsr4_indicator: false,
            xess_upgrade: false,
            ray_tracing: false,
            dxvk_async: false,
            dxvk_hud: false,
            vkbasalt: false,
            desktop_shortcut: false,
            hidden: false,
            steam_runtime: false,
            umu: false,
            umu_id: String::new(),
            umu_store: String::new(),
            installed_runtimes: Vec::new(),
        };

        fs::write(
            container.join("doors.json"),
            serde_json::to_string_pretty(&cfg).unwrap(),
        )
        .unwrap();
        cfg
    }

    #[test]
    fn test_move_game_preserves_symlinks_and_rewrites_paths() {
        let root = make_temp_test_root("full");
        let cfg = make_sample_game(&root, "SampleGame");
        let target_disk = DiskInfo {
            label: "DiskB".to_string(),
            doors_root: root.join("disk_b/Doors"),
            free_bytes: 100 * 1024 * 1024 * 1024,
        };
        let state_path = root.join("pending_moves.json");

        let plan = plan_move(&cfg, &target_disk).unwrap();
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = execute_move_internal(&plan, &state_path, false, cancel, |_| {}).unwrap();

        let MoveOutcome::Completed(new_cfg) = outcome else {
            panic!("Expected Completed outcome");
        };

        assert!(!cfg.container_dir.exists(), "Old container must be removed");
        assert!(new_cfg.container_dir.exists(), "New container must exist");
        assert_eq!(new_cfg.container_dir, root.join("disk_b/Doors/SampleGame"));
        assert_eq!(
            new_cfg.main_exe,
            root.join("disk_b/Doors/SampleGame/game/App.exe")
        );
        assert_eq!(
            new_cfg.icon_png,
            Some(root.join("disk_b/Doors/SampleGame/icon.png"))
        );

        // Symlink z: must still be a symlink pointing to "/"
        let z_link = new_cfg.container_dir.join("pfx/dosdevices/z:");
        assert!(fs::symlink_metadata(&z_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(&z_link).unwrap(), PathBuf::from("/"));

        // Pending moves file must be cleared
        assert!(load_pending_moves_from(&state_path).is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn test_move_resume_and_cleanup() {
        let root = make_temp_test_root("resume");
        let cfg = make_sample_game(&root, "ResumeGame");
        let target_disk = DiskInfo {
            label: "DiskB".to_string(),
            doors_root: root.join("disk_b/Doors"),
            free_bytes: 100 * 1024 * 1024 * 1024,
        };
        let state_path = root.join("pending_moves.json");
        let plan = plan_move(&cfg, &target_disk).unwrap();

        // Simulate an interrupted move: create temp dir with one partial/corrupt file and record state
        fs::create_dir_all(plan.temp_target_dir.join("game")).unwrap();
        fs::write(plan.temp_target_dir.join("game/App.exe"), vec![0x00u8; 10]).unwrap();
        upsert_pending_move_at(&state_path, &plan).unwrap();

        assert_eq!(load_pending_moves_from(&state_path).len(), 1);
        assert!(cfg.container_dir.exists());

        // Resume should fix the partial file, complete verification, and clean up old dir
        let cancel = Arc::new(AtomicBool::new(false));
        let outcome = execute_move_internal(&plan, &state_path, false, cancel, |_| {}).unwrap();
        assert!(matches!(outcome, MoveOutcome::Completed(_)));
        assert!(!cfg.container_dir.exists());
        assert_eq!(
            fs::metadata(plan.final_target_dir.join("game/App.exe"))
                .unwrap()
                .len(),
            4096
        );
        assert!(load_pending_moves_from(&state_path).is_empty());

        // Test cleanup_pending_move leaves source intact
        let cfg2 = make_sample_game(&root, "CleanupGame");
        let plan2 = plan_move(&cfg2, &target_disk).unwrap();
        fs::create_dir_all(&plan2.temp_target_dir).unwrap();
        fs::write(plan2.temp_target_dir.join("partial.bin"), vec![1u8; 16]).unwrap();
        upsert_pending_move_at(&state_path, &plan2).unwrap();

        cleanup_pending_move_at(&state_path, &plan2).unwrap();
        assert!(!plan2.temp_target_dir.exists());
        assert!(cfg2.container_dir.exists(), "Source must NEVER be touched on cleanup");
        assert!(load_pending_moves_from(&state_path).is_empty());

        let _ = fs::remove_dir_all(&root);
    }
}
