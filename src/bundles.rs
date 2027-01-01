use crate::logging::ConsoleLogger;
use crate::paths::{AppPaths, cross_platform_file_name, normalize_relative_path};
use crate::server::ServerClient;
use futures::{StreamExt, stream};
use indicatif::{ProgressBar, ProgressStyle};
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MANIFEST_ENDPOINT: &str = "singleplayer/bundles";
const FILE_ENDPOINT: &str = "files/bundle/";
const MAX_CONCURRENT_DOWNLOADS: usize = 8;
const MAX_ATTEMPTS_PER_BUNDLE: usize = 3;
const REPORT_INTERVAL_MS: u64 = 100;

/// .NET ticks (100ns intervals) between 0001-01-01T00:00:00Z and 1970-01-01T00:00:00Z.
const DOTNET_UNIX_EPOCH_TICKS: i64 = 621_355_968_000_000_000;

/// One entry of the server's `/singleplayer/bundles` response.
/// Supports both PascalCase and camelCase JSON keys.
#[derive(Debug, Clone, Deserialize)]
pub struct BundleManifestItem {
    #[serde(default, alias = "FileName", alias = "fileName", alias = "filename")]
    pub file_name: String,

    #[serde(default, alias = "ModPath", alias = "modPath", alias = "modpath")]
    pub mod_path: String,

    #[serde(default, alias = "Crc", alias = "crc")]
    pub crc: u32,

    #[serde(default, alias = "Size", alias = "size")]
    pub size: u64,

    #[serde(
        default,
        alias = "ModifiedUtcTicks",
        alias = "modifiedUtcTicks",
        alias = "modifiedutcticks"
    )]
    pub modified_utc_ticks: i64,

    #[serde(default, alias = "Dependencies", alias = "dependencies")]
    #[allow(dead_code)]
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct BundlePlan {
    pub total: usize,
    pub missing: Vec<BundleManifestItem>,
}

impl BundlePlan {
    pub fn present(&self) -> usize {
        self.total.saturating_sub(self.missing.len())
    }

    pub fn missing_count(&self) -> usize {
        self.missing.len()
    }

    pub fn missing_bytes(&self) -> u64 {
        self.missing.iter().map(|b| b.size).sum()
    }
}

pub struct BundleService {
    logger: ConsoleLogger,
    server: ServerClient,
    paths: AppPaths,
}

impl BundleService {
    pub fn new(logger: ConsoleLogger, server: ServerClient, paths: AppPaths) -> Self {
        Self {
            logger,
            server,
            paths,
        }
    }

    pub async fn plan(&self) -> Option<BundlePlan> {
        let manifest: Vec<BundleManifestItem> = match self.server.get_json(MANIFEST_ENDPOINT).await {
            Ok(items) => items,
            Err(err) => {
                self.logger
                    .error(format!("Could not fetch the bundle manifest from the server.\n{err}"));
                return None;
            }
        };

        let total = manifest.len();
        let paths = self.paths.clone();

        // File existence & CRC checks can hit disk; run them on a blocking thread so the spinner stays smooth
        let missing = tokio::task::spawn_blocking(move || {
            manifest
                .into_iter()
                .filter(|bundle| !is_available(&paths, bundle))
                .collect::<Vec<_>>()
        })
        .await
        .ok()?;

        Some(BundlePlan { total, missing })
    }

    pub async fn acquire_bundles(&self) -> bool {
        let spinner = ProgressBar::new_spinner();
        spinner.set_style(
            ProgressStyle::with_template("{spinner:.cyan} {msg}")
                .unwrap_or_else(|_| ProgressStyle::default_spinner()),
        );
        spinner.set_message("Verifying bundles...");
        spinner.enable_steady_tick(Duration::from_millis(80));
        self.logger.set_progress_bar(Some(spinner.clone()));

        let plan = self.plan().await;

        spinner.finish_and_clear();
        self.logger.set_progress_bar(None);

        let Some(plan) = plan else {
            return false;
        };

        if plan.total == 0 {
            self.logger.info("The server published no bundles.");
            return true;
        }

        if plan.missing_count() == 0 {
            self.logger
                .info(format!("All {} bundle(s) are already present.", plan.total));
            return true;
        }

        let total_missing_bytes = plan.missing_bytes();
        self.logger.info(format!(
            "{} of {} bundle(s) present, {} to download ({}).",
            plan.present(),
            plan.total,
            plan.missing_count(),
            format_bytes(total_missing_bytes)
        ));

        self.download(plan).await
    }

    async fn download(&self, plan: BundlePlan) -> bool {
        let total_bundles = plan.total;
        let total_bytes = plan.missing_bytes();
        let use_byte_progress = total_bytes > 0;

        let pb = ProgressBar::new(if use_byte_progress {
            total_bytes
        } else {
            plan.missing_count() as u64
        });

        let style = ProgressStyle::with_template(
            "{spinner:.green} {msg} [{bar:30.cyan/blue}] {percent}% (ETA {eta})",
        )
        .unwrap_or_else(|_| ProgressStyle::default_bar())
        .progress_chars("=>-");
        pb.set_style(style);
        pb.set_message("Downloading bundles");
        pb.enable_steady_tick(Duration::from_millis(100));
        self.logger.set_progress_bar(Some(pb.clone()));

        let initial_present = plan.present();
        let completed = Arc::new(AtomicUsize::new(initial_present));
        let downloaded_bytes = Arc::new(AtomicU64::new(0));
        let failures: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let started = Instant::now();
        let last_report_ms = Arc::new(AtomicU64::new(0));
        let last_report_bytes = Arc::new(AtomicU64::new(0));
        let last_speed = Arc::new(Mutex::new(0.0_f64));

        let report_progress = {
            let pb = pb.clone();
            let completed = Arc::clone(&completed);
            let downloaded_bytes = Arc::clone(&downloaded_bytes);
            let last_report_ms = Arc::clone(&last_report_ms);
            let last_report_bytes = Arc::clone(&last_report_bytes);
            let last_speed = Arc::clone(&last_speed);

            Arc::new(move |bundle_name: &str| {
                let now_ms = started.elapsed().as_millis() as u64;
                let prev_ms = last_report_ms.load(Ordering::Relaxed);
                if now_ms.saturating_sub(prev_ms) < REPORT_INTERVAL_MS {
                    return;
                }
                if last_report_ms
                    .compare_exchange(prev_ms, now_ms, Ordering::SeqCst, Ordering::Relaxed)
                    .is_err()
                {
                    return;
                }

                let running = downloaded_bytes.load(Ordering::Relaxed);
                let prev_bytes = last_report_bytes.swap(running, Ordering::Relaxed);
                let window_secs = (now_ms.saturating_sub(prev_ms)) as f64 / 1000.0;

                // Never allow negative speeds if a failed attempt rolled back its partial bytes
                let speed = if window_secs > 0.0 {
                    let delta = running.saturating_sub(prev_bytes) as f64;
                    let s = delta / window_secs;
                    if let Ok(mut guard) = last_speed.lock() {
                        *guard = s;
                    }
                    s
                } else {
                    last_speed.lock().map(|g| *g).unwrap_or(0.0)
                };

                let cur = completed.load(Ordering::Relaxed);
                if use_byte_progress {
                    pb.set_position(running.min(total_bytes));
                } else {
                    pb.set_position(cur.saturating_sub(initial_present) as u64);
                }

                let short_name = cross_platform_file_name(bundle_name);
                pb.set_message(format!(
                    "{short_name} ({cur}/{total_bundles}, {} / {}, {}/s)",
                    format_bytes(running),
                    format_bytes(total_bytes),
                    format_bytes(speed as u64)
                ));
            })
        };

        let server = self.server.clone();
        let paths = self.paths.clone();
        let logger = self.logger.clone();

        stream::iter(plan.missing)
            .map(|bundle| {
                let server = server.clone();
                let paths = paths.clone();
                let logger = logger.clone();
                let completed = Arc::clone(&completed);
                let downloaded_bytes = Arc::clone(&downloaded_bytes);
                let failures = Arc::clone(&failures);
                let report_progress = Arc::clone(&report_progress);

                async move {
                    let destination = match cache_path_for(&paths, &bundle) {
                        Ok(p) => p,
                        Err(err) => {
                            logger.error(format!(
                                "Skipping unsafe bundle path '{}': {err}",
                                bundle.file_name
                            ));
                            if let Ok(mut f) = failures.lock() {
                                f.push(bundle.file_name);
                            }
                            return;
                        }
                    };

                    for attempt in 1..=MAX_ATTEMPTS_PER_BUNDLE {
                        let mut last_reported: u64 = 0;

                        let expected_size = Some(bundle.size);
                        let expected_crc = Some(bundle.crc);

                        let result = server
                            .download_file(
                                FILE_ENDPOINT,
                                &bundle.file_name,
                                &destination,
                                expected_size,
                                expected_crc,
                                |written| {
                                    let delta = written.saturating_sub(last_reported);
                                    if delta > 0 {
                                        downloaded_bytes.fetch_add(delta, Ordering::Relaxed);
                                        last_reported = written;
                                    }
                                    report_progress(&bundle.file_name);
                                },
                            )
                            .await;

                        match result {
                            Ok(()) => {
                                completed.fetch_add(1, Ordering::Relaxed);
                                return;
                            }
                            Err(err) if attempt < MAX_ATTEMPTS_PER_BUNDLE => {
                                rollback_bytes(&downloaded_bytes, last_reported);
                                logger.warn(format!(
                                    "Download of '{}' failed, attempt {attempt}: {err}",
                                    bundle.file_name
                                ));
                            }
                            Err(err) => {
                                rollback_bytes(&downloaded_bytes, last_reported);
                                logger.error(format!(
                                    "Giving up on '{}': {err}",
                                    bundle.file_name
                                ));
                                if let Ok(mut f) = failures.lock() {
                                    f.push(bundle.file_name.clone());
                                }
                                return;
                            }
                        }
                    }
                }
            })
            .buffer_unordered(MAX_CONCURRENT_DOWNLOADS)
            .collect::<Vec<()>>()
            .await;

        let failed_list = failures.lock().map(|f| f.clone()).unwrap_or_default();

        if !failed_list.is_empty() {
            pb.abandon();
            self.logger.set_progress_bar(None);
            self.logger.error(format!(
                "Failed to download {} bundle(s), e.g. '{}'.",
                failed_list.len(),
                failed_list[0]
            ));
            return false;
        }

        if use_byte_progress {
            pb.set_position(total_bytes);
        } else {
            pb.set_position(pb.length().unwrap_or(0));
        }
        pb.finish_with_message(format!(
            "Downloaded all {total_bundles} bundle(s) ({})",
            format_bytes(total_bytes)
        ));
        self.logger.set_progress_bar(None);
        true
    }
}

fn rollback_bytes(counter: &AtomicU64, amount: u64) {
    let mut cur = counter.load(Ordering::Relaxed);
    loop {
        let next = cur.saturating_sub(amount);
        match counter.compare_exchange_weak(cur, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break,
            Err(actual) => cur = actual,
        }
    }
}

fn is_available(paths: &AppPaths, bundle: &BundleManifestItem) -> bool {
    if let Ok(cache_path) = cache_path_for(paths, bundle)
        && let Ok(meta) = std::fs::metadata(&cache_path)
        && meta.is_file()
        && meta.len() == bundle.size
    {
        return true;
    }

    let Ok(mod_path) = mod_path_for(paths, bundle) else {
        return false;
    };

    let Ok(meta) = std::fs::metadata(&mod_path) else {
        return false;
    };

    if !meta.is_file() || meta.len() != bundle.size {
        return false;
    }

    // Same size and write time means this is the same file the server hashed
    if let Ok(modified) = meta.modified()
        && system_time_to_dotnet_ticks(modified) == Some(bundle.modified_utc_ticks)
    {
        return true;
    }

    hash_file_crc32(&mod_path).ok() == Some(bundle.crc)
}

fn cache_path_for(paths: &AppPaths, bundle: &BundleManifestItem) -> anyhow::Result<PathBuf> {
    let rel = normalize_relative_path(&bundle.file_name)?;
    Ok(paths
        .bundle_cache
        .join(format!("{:08X}", bundle.crc))
        .join(rel))
}

fn mod_path_for(paths: &AppPaths, bundle: &BundleManifestItem) -> anyhow::Result<PathBuf> {
    let mod_rel = normalize_relative_path(&bundle.mod_path)?;
    let file_rel = normalize_relative_path(&bundle.file_name)?;
    Ok(paths
        .runtime
        .join(mod_rel)
        .join("bundles")
        .join(file_rel))
}

pub fn hash_file_crc32(path: &Path) -> std::io::Result<u32> {
    let mut file = File::open(path)?;
    let mut hasher = crc32fast::Hasher::new();
    let mut buf = [0u8; 81920];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize())
}

pub fn system_time_to_dotnet_ticks(time: SystemTime) -> Option<i64> {
    let dur = time.duration_since(UNIX_EPOCH).ok()?;
    let secs_ticks = (dur.as_secs() as i64).checked_mul(10_000_000)?;
    let subsec_ticks = (dur.subsec_nanos() as i64) / 100;
    DOTNET_UNIX_EPOCH_TICKS
        .checked_add(secs_ticks)?
        .checked_add(subsec_ticks)
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }

    // Format up to 2 decimal places, trimming trailing zeros like C#'s "0.##"
    let formatted = format!("{value:.2}");
    let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1024), "1 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1024 * 1024 * 5), "5 MB");
    }

    #[test]
    fn converts_unix_epoch_to_dotnet_ticks() {
        assert_eq!(
            system_time_to_dotnet_ticks(UNIX_EPOCH),
            Some(621_355_968_000_000_000)
        );
    }

    #[test]
    fn deserializes_both_pascal_and_camel_case_manifest() {
        let json = r#"[
            { "FileName": "a.bundle", "ModPath": "user/mods/foo", "Crc": 305419896, "Size": 100, "ModifiedUtcTicks": 123, "Dependencies": [] },
            { "fileName": "b.bundle", "modPath": "user\\mods\\bar", "crc": 42, "size": 200, "modifiedUtcTicks": 456, "dependencies": ["a.bundle"] }
        ]"#;
        let items: Vec<BundleManifestItem> = serde_json::from_str(json).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].file_name, "a.bundle");
        assert_eq!(items[0].crc, 0x1234_5678);
        assert_eq!(items[1].file_name, "b.bundle");
        assert_eq!(items[1].mod_path, r"user\mods\bar");
    }
}
