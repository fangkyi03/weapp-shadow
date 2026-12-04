use crate::project::MiniProgramProject;
use crate::watcher::FileBatchDiff;
use anyhow::Result;
use lru::LruCache;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;
use tracing::{info, warn};
use walkdir::WalkDir;

const DEFAULT_WCC_PATH: &str =
    "/Applications/wechatwebdevtools.app/Contents/Resources/app.asar.unpacked/node_modules/wcc-exec/wcc";
const DEFAULT_WCSC_PATH: &str =
    "/Applications/wechatwebdevtools.app/Contents/Resources/app.asar.unpacked/node_modules/wcc-exec/wcsc";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PackageStatus {
    Idle,
    Compiled,
    Dirty,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompileResult {
    pub package: String,
    pub wxml_count: usize,
    pub wxss_count: usize,
    pub cache_hits: usize,
    pub elapsed_ms: u64,
    pub used_official_binary: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct CompileMetrics {
    pub total_compiles: u64,
    pub total_cache_hits: u64,
    pub total_cache_misses: u64,
    pub last_compile_ms: u64,
    pub wcc_available: bool,
    pub wcsc_available: bool,
    pub active_packages: Vec<String>,
    pub package_states: HashMap<String, PackageStatus>,
}

pub struct LazyCompiler {
    project: Arc<MiniProgramProject>,
    wcc_path: Option<PathBuf>,
    wcsc_path: Option<PathBuf>,
    cache: Mutex<LruCache<String, String>>,
    active_packages: Mutex<HashSet<String>>,
    package_states: Mutex<HashMap<String, PackageStatus>>,
    metrics: Mutex<CompileMetrics>,
}

impl LazyCompiler {
    pub fn new(project: Arc<MiniProgramProject>, cache_capacity: usize) -> Self {
        let wcc_path = Path::new(DEFAULT_WCC_PATH)
            .exists()
            .then(|| PathBuf::from(DEFAULT_WCC_PATH));
        let wcsc_path = Path::new(DEFAULT_WCSC_PATH)
            .exists()
            .then(|| PathBuf::from(DEFAULT_WCSC_PATH));

        let mut active = HashSet::new();
        active.insert("__main__".to_string());

        let mut states = HashMap::new();
        for key in project.all_package_keys() {
            states.insert(key, PackageStatus::Idle);
        }

        let metrics = CompileMetrics {
            wcc_available: wcc_path.is_some(),
            wcsc_available: wcsc_path.is_some(),
            active_packages: vec!["__main__".to_string()],
            package_states: states.clone(),
            ..Default::default()
        };

        let cap = NonZeroUsize::new(cache_capacity.max(64)).unwrap();
        Self {
            project,
            wcc_path,
            wcsc_path,
            cache: Mutex::new(LruCache::new(cap)),
            active_packages: Mutex::new(active),
            package_states: Mutex::new(states),
            metrics: Mutex::new(metrics),
        }
    }

    pub fn metrics(&self) -> CompileMetrics {
        let mut m = self.metrics.lock().clone();
        let mut active: Vec<String> = self.active_packages.lock().iter().cloned().collect();
        active.sort();
        m.active_packages = active;
        m.package_states = self.package_states.lock().clone();
        m
    }

    pub fn clear_cache(&self) {
        self.cache.lock().clear();
        for state in self.package_states.lock().values_mut() {
            *state = PackageStatus::Dirty;
        }
    }

    /// Handle a coalesced file batch: only immediately compile active packages, mark others Dirty.
    pub fn on_file_batch(&self, diff: &FileBatchDiff) -> Vec<CompileResult> {
        let active = self.active_packages.lock().clone();
        let mut results = Vec::new();

        for pkg in &diff.affected_packages {
            if active.contains(pkg) {
                if let Ok(res) = self.compile_package(pkg) {
                    results.push(res);
                }
            } else {
                self.package_states
                    .lock()
                    .insert(pkg.clone(), PackageStatus::Dirty);
            }
        }
        results
    }

    /// Mark a package active and lazily compile it if Idle or Dirty.
    pub fn activate_and_compile(&self, package: &str) -> Result<CompileResult> {
        self.active_packages.lock().insert(package.to_string());
        self.compile_package(package)
    }

    pub fn compile_package(&self, package: &str) -> Result<CompileResult> {
        let start = Instant::now();
        let scan_dir = if package == "__main__" {
            self.project.miniprogram_dir.clone()
        } else {
            self.project.miniprogram_dir.join(package)
        };

        let mut wxml_files = Vec::new();
        let mut wxss_files = Vec::new();

        if scan_dir.exists() {
            for entry in WalkDir::new(&scan_dir).into_iter().filter_map(|e| e.ok()) {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if package == "__main__" {
                    if let Ok(rel) = path.strip_prefix(&self.project.miniprogram_dir) {
                        let rel_str = rel.to_string_lossy().replace('\\', "/");
                        if self.project.resolve_package_for_rel_path(&rel_str) != "__main__" {
                            continue;
                        }
                    }
                }
                match path.extension().and_then(|e| e.to_str()) {
                    Some("wxml") => wxml_files.push(path.to_path_buf()),
                    Some("wxss") => wxss_files.push(path.to_path_buf()),
                    _ => {}
                }
            }
        }

        let mut cache_hits = 0usize;
        let mut cache_misses = 0usize;
        let mut used_official = false;

        // Compile WXML files (with BLAKE3 LRU cache)
        for file in &wxml_files {
            if let Ok(bytes) = std::fs::read(file) {
                let key = format!("wxml:{}", blake3::hash(&bytes).to_hex());
                if self.cache.lock().get(&key).is_some() {
                    cache_hits += 1;
                    continue;
                }
                cache_misses += 1;
                let compiled = if let Some(wcc) = &self.wcc_path {
                    used_official = true;
                    run_compiler_binary(wcc, &self.project.miniprogram_dir, file)
                        .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).to_string())
                } else {
                    String::from_utf8_lossy(&bytes).to_string()
                };
                self.cache.lock().put(key, compiled);
            }
        }

        // Compile WXSS files (with BLAKE3 LRU cache)
        for file in &wxss_files {
            if let Ok(bytes) = std::fs::read(file) {
                let key = format!("wxss:{}", blake3::hash(&bytes).to_hex());
                if self.cache.lock().get(&key).is_some() {
                    cache_hits += 1;
                    continue;
                }
                cache_misses += 1;
                let compiled = if let Some(wcsc) = &self.wcsc_path {
                    used_official = true;
                    run_compiler_binary(wcsc, &self.project.miniprogram_dir, file)
                        .unwrap_or_else(|_| String::from_utf8_lossy(&bytes).to_string())
                } else {
                    String::from_utf8_lossy(&bytes).to_string()
                };
                self.cache.lock().put(key, compiled);
            }
        }

        let elapsed_ms = start.elapsed().as_millis() as u64;
        self.package_states
            .lock()
            .insert(package.to_string(), PackageStatus::Compiled);

        {
            let mut m = self.metrics.lock();
            m.total_compiles += 1;
            m.total_cache_hits += cache_hits as u64;
            m.total_cache_misses += cache_misses as u64;
            m.last_compile_ms = elapsed_ms;
        }

        info!(
            "LazyCompiled package={} wxml={} wxss={} cache_hits={} elapsed={}ms",
            package,
            wxml_files.len(),
            wxss_files.len(),
            cache_hits,
            elapsed_ms
        );

        Ok(CompileResult {
            package: package.to_string(),
            wxml_count: wxml_files.len(),
            wxss_count: wxss_files.len(),
            cache_hits,
            elapsed_ms,
            used_official_binary: used_official,
        })
    }
}

fn run_compiler_binary(bin: &Path, workdir: &Path, target: &Path) -> Result<String> {
    let rel = target.strip_prefix(workdir).unwrap_or(target);
    let output = Command::new(bin)
        .current_dir(workdir)
        .arg("-d")
        .arg(rel)
        .output()?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        warn!(
            "Compiler {:?} returned non-zero for {:?}",
            bin.file_name(),
            rel
        );
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn test_lazy_compiler_marks_inactive_dirty_and_caches() {
        let dir = tempdir().unwrap();
        let dist = dir.path().join("dist");
        fs::create_dir_all(dist.join("pages/index")).unwrap();
        fs::create_dir_all(dist.join("pages/sub")).unwrap();
        fs::write(dir.path().join("project.config.json"), r#"{"miniprogramRoot":"dist/"}"#).unwrap();
        fs::write(
            dist.join("app.json"),
            r#"{"pages":["pages/index/index"],"subPackages":[{"root":"pages/sub","pages":["a"]}]}"#,
        )
        .unwrap();
        fs::write(dist.join("pages/index/index.wxml"), "<view>hi</view>").unwrap();
        fs::write(dist.join("pages/sub/a.wxml"), "<view>sub</view>").unwrap();

        let proj = Arc::new(MiniProgramProject::load(dir.path()).unwrap());
        let compiler = LazyCompiler::new(proj, 128);

        let r1 = compiler.compile_package("__main__").unwrap();
        assert_eq!(r1.wxml_count, 1);
        assert_eq!(r1.cache_hits, 0);

        let r2 = compiler.compile_package("__main__").unwrap();
        assert_eq!(r2.cache_hits, 1);

        let diff = FileBatchDiff {
            batch_id: 1,
            timestamp_ms: 0,
            raw_events: 1,
            ignored_files: 0,
            skipped_unchanged: 0,
            changed_files: vec!["pages/sub/a.wxml".to_string()],
            removed_files: vec![],
            affected_packages: vec!["pages/sub".to_string()],
        };
        let batch_res = compiler.on_file_batch(&diff);
        assert!(batch_res.is_empty()); // inactive subpackage is NOT compiled eagerly
        assert_eq!(
            compiler.metrics().package_states.get("pages/sub"),
            Some(&PackageStatus::Dirty)
        );
    }
}
