use crate::project::MiniProgramProject;
use anyhow::Result;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{broadcast, mpsc};
use tracing::{debug, info};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatcherConfig {
    /// Debounce window in milliseconds to coalesce bursts of file changes (e.g. Taro rebuilds).
    pub debounce_ms: u64,
    /// File extensions/suffixes to ignore (e.g. ".map", ".DS_Store").
    pub ignore_suffixes: Vec<String>,
}

impl Default for WatcherConfig {
    fn default() -> Self {
        Self {
            debounce_ms: 120,
            ignore_suffixes: vec![
                ".js.map".to_string(),
                ".css.map".to_string(),
                ".wxss.map".to_string(),
                ".DS_Store".to_string(),
                ".swp".to_string(),
                ".tmp".to_string(),
            ],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileBatchDiff {
    pub batch_id: u64,
    pub timestamp_ms: u64,
    pub raw_events: usize,
    pub ignored_files: usize,
    pub skipped_unchanged: usize,
    pub changed_files: Vec<String>,
    pub removed_files: Vec<String>,
    pub affected_packages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WatcherMetrics {
    pub total_batches: u64,
    pub total_raw_events: u64,
    pub total_ignored_files: u64,
    pub total_skipped_unchanged: u64,
    pub total_changed_files: u64,
    pub last_batch: Option<FileBatchDiff>,
}

pub struct WatcherHandle {
    _watcher: RecommendedWatcher,
    pub tx: broadcast::Sender<FileBatchDiff>,
    pub metrics: Arc<Mutex<WatcherMetrics>>,
}

impl WatcherHandle {
    pub fn start(project: Arc<MiniProgramProject>, config: WatcherConfig) -> Result<Self> {
        let watch_dir = project.miniprogram_dir.clone();
        Self::start_on_dir(project, watch_dir, None, config)
    }

    pub fn start_on_dir(
        project: Arc<MiniProgramProject>,
        watch_dir: PathBuf,
        target_dir: Option<PathBuf>,
        config: WatcherConfig,
    ) -> Result<Self> {
        let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
        let (batch_tx, _) = broadcast::channel::<FileBatchDiff>(128);
        let metrics = Arc::new(Mutex::new(WatcherMetrics::default()));

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(event) = res {
                if !event.paths.is_empty() {
                    let _ = raw_tx.send(event.paths);
                }
            }
        })?;

        watcher.watch(&watch_dir, RecursiveMode::Recursive)?;
        info!(
            "Started Rust file watcher on {:?} (debounce={}ms)",
            watch_dir, config.debounce_ms
        );

        let batch_tx_clone = batch_tx.clone();
        let metrics_clone = Arc::clone(&metrics);
        let root_dir = watch_dir;

        tokio::spawn(async move {
            let mut hash_cache: HashMap<String, [u8; 32]> = HashMap::new();
            let mut batch_id: u64 = 0;
            let debounce = Duration::from_millis(config.debounce_ms);

            while let Some(first_paths) = raw_rx.recv().await {
                let mut pending_paths: HashSet<PathBuf> = HashSet::new();
                let mut raw_events = first_paths.len();
                for p in first_paths {
                    pending_paths.insert(p);
                }

                // Coalesce all events arriving within the debounce window
                let sleep = tokio::time::sleep(debounce);
                tokio::pin!(sleep);
                loop {
                    tokio::select! {
                        Some(more) = raw_rx.recv() => {
                            raw_events += more.len();
                            for p in more {
                                pending_paths.insert(p);
                            }
                        }
                        _ = &mut sleep => {
                            break;
                        }
                    }
                }

                let diff = process_batch_with_target(
                    &project,
                    &root_dir,
                    target_dir.as_deref(),
                    &config,
                    pending_paths,
                    raw_events,
                    &mut hash_cache,
                    &mut batch_id,
                );

                if !diff.changed_files.is_empty()
                    || !diff.removed_files.is_empty()
                    || diff.raw_events > 0
                {
                    let mut m = metrics_clone.lock();
                    m.total_batches += 1;
                    m.total_raw_events += diff.raw_events as u64;
                    m.total_ignored_files += diff.ignored_files as u64;
                    m.total_skipped_unchanged += diff.skipped_unchanged as u64;
                    m.total_changed_files += diff.changed_files.len() as u64;
                    m.last_batch = Some(diff.clone());
                    drop(m);

                    debug!(
                        "Batch #{}: raw={}, changed={}, skipped_unchanged={}, ignored={}, pkgs={:?}",
                        diff.batch_id,
                        diff.raw_events,
                        diff.changed_files.len(),
                        diff.skipped_unchanged,
                        diff.ignored_files,
                        diff.affected_packages
                    );
                    let _ = batch_tx_clone.send(diff);
                }
            }
        });

        Ok(Self {
            _watcher: watcher,
            tx: batch_tx,
            metrics,
        })
    }
}

pub fn process_batch(
    project: &MiniProgramProject,
    root_dir: &Path,
    config: &WatcherConfig,
    pending_paths: HashSet<PathBuf>,
    raw_events: usize,
    hash_cache: &mut HashMap<String, [u8; 32]>,
    batch_id: &mut u64,
) -> FileBatchDiff {
    process_batch_with_target(project, root_dir, None, config, pending_paths, raw_events, hash_cache, batch_id)
}

pub fn process_batch_with_target(
    project: &MiniProgramProject,
    root_dir: &Path,
    target_dir: Option<&Path>,
    config: &WatcherConfig,
    pending_paths: HashSet<PathBuf>,
    raw_events: usize,
    hash_cache: &mut HashMap<String, [u8; 32]>,
    batch_id: &mut u64,
) -> FileBatchDiff {
    *batch_id += 1;
    let mut ignored_files = 0;
    let mut skipped_unchanged = 0;
    let mut changed_files = Vec::new();
    let mut removed_files = Vec::new();
    let mut affected_pkgs: HashSet<String> = HashSet::new();

    // Expand any directory events (macOS FSEvents often coalesces new subdir creations into a single dir event)
    let mut expanded_paths: HashSet<PathBuf> = HashSet::new();
    for path in pending_paths {
        if path.is_dir() {
            for entry in walkdir::WalkDir::new(&path).into_iter().filter_map(|e| e.ok()) {
                if entry.path().is_file() {
                    expanded_paths.insert(entry.path().to_path_buf());
                }
            }
        } else {
            expanded_paths.insert(path);
        }
    }

    for path in expanded_paths {
        let rel = match path.strip_prefix(root_dir) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        if rel.is_empty() {
            continue;
        }
        if config.ignore_suffixes.iter().any(|s| rel.ends_with(s)) {
            ignored_files += 1;
            continue;
        }

        if !path.exists() {
            if hash_cache.remove(&rel).is_some() {
                affected_pkgs.insert(project.resolve_package_for_rel_path(&rel));
                removed_files.push(rel);
            }
            continue;
        }

        if path.is_dir() {
            continue;
        }

        if let Ok(bytes) = fs::read(&path) {
            let hash = *blake3::hash(&bytes).as_bytes();
            let target_missing = target_dir.map(|td| !td.join(&rel).exists()).unwrap_or(false);
            if !target_missing && hash_cache.get(&rel).map(|h| h == &hash).unwrap_or(false) {
                skipped_unchanged += 1;
                continue;
            }
            hash_cache.insert(rel.clone(), hash);
            affected_pkgs.insert(project.resolve_package_for_rel_path(&rel));
            changed_files.push(rel);
        }
    }

    let timestamp_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let mut affected_packages: Vec<String> = affected_pkgs.into_iter().collect();
    affected_packages.sort();

    FileBatchDiff {
        batch_id: *batch_id,
        timestamp_ms,
        raw_events,
        ignored_files,
        skipped_unchanged,
        changed_files,
        removed_files,
        affected_packages,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_batch_dedup_and_ignore_sourcemap() {
        let dir = tempdir().unwrap();
        let dist = dir.path().join("dist");
        fs::create_dir_all(dist.join("pages/index")).unwrap();
        fs::write(dir.path().join("project.config.json"), r#"{"miniprogramRoot":"dist/"}"#).unwrap();
        fs::write(dist.join("app.json"), r#"{"pages":["pages/index/index"]}"#).unwrap();

        let proj = MiniProgramProject::load(dir.path()).unwrap();
        let cfg = WatcherConfig::default();
        let mut hash_cache = HashMap::new();
        let mut batch_id = 0;

        let js_file = proj.miniprogram_dir.join("pages/index/index.js");
        let map_file = proj.miniprogram_dir.join("pages/index/index.js.map");
        fs::write(&js_file, "console.log(1)").unwrap();
        fs::write(&map_file, "{}").unwrap();

        let mut set1 = HashSet::new();
        set1.insert(js_file.clone());
        set1.insert(map_file.clone());

        let diff1 = process_batch(&proj, &proj.miniprogram_dir, &cfg, set1, 2, &mut hash_cache, &mut batch_id);
        assert_eq!(diff1.changed_files.len(), 1);
        assert_eq!(diff1.ignored_files, 1);
        assert_eq!(diff1.skipped_unchanged, 0);

        // Second batch with identical content should be skipped by BLAKE3
        let mut set2 = HashSet::new();
        set2.insert(js_file.clone());
        let diff2 = process_batch(&proj, &proj.miniprogram_dir, &cfg, set2, 1, &mut hash_cache, &mut batch_id);
        assert_eq!(diff2.changed_files.len(), 0);
        assert_eq!(diff2.skipped_unchanged, 1);
    }
}
