use crate::logging::ConsoleLogger;
use crate::paths::{AppPaths, strip_trailing_suffix};
use hdiffpatch_rs::patchers::HDiff;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const BACKUP_EXTENSION: &str = ".spt-bak";
const TEMP_EXTENSION: &str = ".spt-tmp";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PatchResult {
    pub ok: bool,
    pub patched: usize,
    pub total: usize,
}

pub struct FilePatcher {
    logger: ConsoleLogger,
}

impl FilePatcher {
    pub fn new(logger: ConsoleLogger) -> Self {
        Self { logger }
    }

    pub fn run(&self, target_root: &Path, patch_dir: &Path) -> PatchResult {
        let mut patch_files: Vec<PathBuf> = WalkDir::new(patch_dir)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(|path| {
                path.extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("delta"))
            })
            .collect();

        // Sort deterministically across filesystems (especially Linux ext4/xfs)
        patch_files.sort();

        let total = patch_files.len();
        let mut patched = 0;

        for patch_file in &patch_files {
            let Ok(rel) = patch_file.strip_prefix(patch_dir) else {
                self.logger.error(format!(
                    "Could not resolve relative path for patch '{}'.",
                    patch_file.display()
                ));
                return PatchResult {
                    ok: false,
                    patched,
                    total,
                };
            };

            let Some(target_rel) = strip_trailing_suffix(rel, ".delta") else {
                self.logger.error(format!(
                    "Could not strip '.delta' suffix from '{}'.",
                    rel.display()
                ));
                return PatchResult {
                    ok: false,
                    patched,
                    total,
                };
            };

            let target_file = target_root.join(target_rel);
            if !self.patch_file(&target_file, patch_file) {
                return PatchResult {
                    ok: false,
                    patched,
                    total,
                };
            }

            patched += 1;
        }

        PatchResult {
            ok: true,
            patched,
            total,
        }
    }

    /// Deltas are built against the untouched files, so any previous patch has to be rolled back first.
    pub fn restore(&self, target_root: &Path) {
        let mut backups: Vec<PathBuf> = WalkDir::new(target_root)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_file())
            .map(|entry| entry.into_path())
            .filter(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(BACKUP_EXTENSION))
            })
            .collect();

        backups.sort();

        for backup in backups {
            let Some(target_file) = strip_trailing_suffix(&backup, BACKUP_EXTENSION) else {
                continue;
            };

            if let Err(err) = restore_single_backup(&backup, &target_file) {
                self.logger.error(format!(
                    "Could not restore '{}':\n{}",
                    target_file.display(),
                    err
                ));
            }
        }
    }

    fn patch_file(&self, target_file: &Path, patch_file: &Path) -> bool {
        if !target_file.exists() {
            self.logger.error(format!(
                "Could not patch '{}', the file does not exist.",
                target_file.display()
            ));
            return false;
        }

        let backup_file = append_suffix(target_file, BACKUP_EXTENSION);
        if !backup_file.exists()
            && let Err(err) = fs::copy(target_file, &backup_file)
        {
            self.logger.error(format!(
                "Could not back up '{}':\n{}",
                target_file.display(),
                err
            ));
            return false;
        }

        // Patch into a sibling temp file first so a failed patch never corrupts the target file
        let temp_file = append_suffix(target_file, TEMP_EXTENSION);

        let (Some(backup_str), Some(patch_str), Some(temp_str)) = (
            backup_file.to_str(),
            patch_file.to_str(),
            temp_file.to_str(),
        ) else {
            self.logger.error(format!(
                "Path contains non-UTF-8 characters: '{}'",
                target_file.display()
            ));
            return false;
        };

        let mut hdiff = HDiff::new(
            backup_str.to_string(),
            patch_str.to_string(),
            temp_str.to_string(),
        );

        if !hdiff.apply() {
            let _ = fs::remove_file(&temp_file);
            self.logger.error(format!(
                "Could not patch '{}' with '{}'.",
                target_file.display(),
                patch_file.display()
            ));
            return false;
        }

        if let Err(err) = replace_file_safely(&temp_file, target_file) {
            let _ = fs::remove_file(&temp_file);
            self.logger.error(format!(
                "Could not replace '{}' with patched output:\n{}",
                target_file.display(),
                err
            ));
            return false;
        }

        true
    }
}

pub struct PatchService {
    logger: ConsoleLogger,
    patcher: FilePatcher,
}

impl PatchService {
    pub fn new(logger: ConsoleLogger) -> Self {
        let patcher = FilePatcher::new(logger.clone());
        Self { logger, patcher }
    }

    pub fn patch_client(&self, paths: &AppPaths) -> bool {
        if !paths.patches.is_dir() {
            self.logger
                .warn("No client patches were found, continuing with the client as-is.");
            return true;
        }

        self.logger.info("Patching the client...");
        self.patcher.restore(&paths.game_root);

        let mut patch_dirs: Vec<PathBuf> = match fs::read_dir(&paths.patches) {
            Ok(entries) => entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect(),
            Err(err) => {
                self.logger.error(format!(
                    "Could not read patches directory '{}':\n{}",
                    paths.patches.display(),
                    err
                ));
                return false;
            }
        };

        // Deterministic patch application order across platforms
        patch_dirs.sort();

        for patch_dir in patch_dirs {
            let name = patch_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("<unknown>");
            let result = self.patcher.run(&paths.game_root, &patch_dir);

            if !result.ok {
                self.logger.error(format!(
                    "Failed to patch the client with '{name}', patched {} of {} file(s).",
                    result.patched, result.total
                ));
                return false;
            }

            self.logger.info(format!(
                "Patched {} file(s) with '{name}'.",
                result.patched
            ));
        }

        true
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os: OsString = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn clear_readonly(path: &Path) -> std::io::Result<()> {
    if let Ok(meta) = fs::metadata(path) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = perms.mode() | 0o200;
                perms.set_mode(mode);
            }
            #[cfg(not(unix))]
            {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
            }
            fs::set_permissions(path, perms)?;
        }
    }
    Ok(())
}

fn restore_single_backup(backup: &Path, target: &Path) -> std::io::Result<()> {
    if target.exists() {
        clear_readonly(target)?;
        fs::remove_file(target)?;
    }
    fs::copy(backup, target)?;
    Ok(())
}

fn replace_file_safely(temp_file: &Path, target_file: &Path) -> std::io::Result<()> {
    if target_file.exists() {
        clear_readonly(target_file)?;
    }
    match fs::rename(temp_file, target_file) {
        Ok(()) => Ok(()),
        Err(_) => {
            // Fallback for platforms/filesystems where rename does not overwrite existing files
            if target_file.exists() {
                fs::remove_file(target_file)?;
            }
            fs::rename(temp_file, target_file)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn restore_recovers_backup_and_preserves_bak_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("Assembly-CSharp.dll");
        let backup = dir.path().join("Assembly-CSharp.dll.spt-bak");

        fs::write(&backup, b"original-bytes").unwrap();
        fs::write(&target, b"patched-bytes").unwrap();

        let patcher = FilePatcher::new(ConsoleLogger::new());
        patcher.restore(dir.path());

        assert_eq!(fs::read(&target).unwrap(), b"original-bytes");
        assert!(backup.exists(), "backup file should remain for future restores");
    }

    #[test]
    fn patch_service_succeeds_when_no_patches_dir_exists() {
        let dir = tempdir().unwrap();
        let paths = AppPaths::from_root(dir.path().to_path_buf());
        let svc = PatchService::new(ConsoleLogger::new());
        assert!(svc.patch_client(&paths));
    }
}
