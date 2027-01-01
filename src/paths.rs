use anyhow::{Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct AppPaths {
    pub game_root: PathBuf,
    pub runtime: PathBuf,
    pub client_executable: PathBuf,
    pub headless_plugin: PathBuf,
    pub client_log: PathBuf,
    pub client_log_prev: PathBuf,
    pub config: PathBuf,
    pub patches: PathBuf,
    pub bundle_cache: PathBuf,
}

impl AppPaths {
    pub fn from_current_dir() -> Result<Self> {
        let game_root = std::env::current_dir()?;
        Ok(Self::from_root(game_root))
    }

    pub fn from_root(game_root: PathBuf) -> Self {
        let runtime = game_root.join("SPT_Runtime");
        let patches_base = if runtime.is_dir() {
            &runtime
        } else {
            &game_root
        };

        let bepinex = game_root.join("BepInEx");

        Self {
            client_executable: game_root.join("EscapeFromTarkov.exe"),
            headless_plugin: bepinex
                .join("plugins")
                .join("Fika")
                .join("Fika.Headless.dll"),
            client_log: bepinex.join("LogOutput.log"),
            client_log_prev: bepinex.join("LogOutput_prev.log"),
            config: game_root.join("HeadlessConfig.json"),
            patches: patches_base.join("SPT_Data").join("Launcher").join("Patches"),
            bundle_cache: runtime.join("user").join("cache").join("bundles"),
            runtime,
            game_root,
        }
    }
}

/// Normalizes a relative path coming from JSON manifests or cross-platform patch trees.
/// Converts both `\` and `/` into native path separators and rejects traversal (`..`) or absolute paths.
pub fn normalize_relative_path(raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(PathBuf::new());
    }

    // Reject Windows drive-letter prefixes like "C:\..."
    if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' {
        bail!("Absolute path with drive letter is not allowed: '{raw}'");
    }

    let mut out = PathBuf::new();
    for segment in trimmed.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            bail!("Path traversal ('..') is not allowed: '{raw}'");
        }
        out.push(segment);
    }

    Ok(out)
}

/// Extracts the filename portion of a path that may use either `/` or `\` separators.
pub fn cross_platform_file_name(raw: &str) -> &str {
    raw.rsplit(['/', '\\'])
        .find(|s| !s.is_empty())
        .unwrap_or(raw)
}

/// Strips a trailing extension suffix (case-insensitive) from a path's filename without touching parent directories.
pub fn strip_trailing_suffix(path: &Path, suffix: &str) -> Option<PathBuf> {
    let file_name = path.file_name()?.to_str()?;
    let lower = file_name.to_ascii_lowercase();
    let suffix_lower = suffix.to_ascii_lowercase();
    if !lower.ends_with(&suffix_lower) {
        return None;
    }
    let new_len = file_name.len() - suffix.len();
    if new_len == 0 {
        return None;
    }
    let new_name = &file_name[..new_len];
    Some(path.with_file_name(new_name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_and_unix_separators() {
        let p = normalize_relative_path(r"user\mods\my_mod/assets\test.bundle").unwrap();
        assert_eq!(
            p,
            PathBuf::from("user")
                .join("mods")
                .join("my_mod")
                .join("assets")
                .join("test.bundle")
        );
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(normalize_relative_path("../escape.dll").is_err());
        assert!(normalize_relative_path(r"foo\..\..\escape.dll").is_err());
        assert!(normalize_relative_path(r"C:\Windows\System32\cmd.exe").is_err());
    }

    #[test]
    fn strips_only_trailing_suffix() {
        let p = Path::new("/tmp/foo.delta/bar.delta.dll.delta");
        let stripped = strip_trailing_suffix(p, ".delta").unwrap();
        assert_eq!(stripped, Path::new("/tmp/foo.delta/bar.delta.dll"));

        let bak = Path::new("/tmp/my.spt-bak.dir/Assembly-CSharp.dll.spt-bak");
        let restored = strip_trailing_suffix(bak, ".spt-bak").unwrap();
        assert_eq!(restored, Path::new("/tmp/my.spt-bak.dir/Assembly-CSharp.dll"));
    }

    #[test]
    fn cross_platform_basename_handles_backslashes() {
        assert_eq!(
            cross_platform_file_name(r"assets\bundles\weapon.bundle"),
            "weapon.bundle"
        );
        assert_eq!(
            cross_platform_file_name("assets/bundles/weapon.bundle"),
            "weapon.bundle"
        );
    }
}
