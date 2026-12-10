use crate::project::MiniProgramProject;
use crate::watcher::FileBatchDiff;
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;
use tracing::info;
use walkdir::WalkDir;

#[derive(Debug, Clone)]
pub struct ShadowSync {
    pub shadow_root: PathBuf,
    pub shadow_miniprogram_dir: PathBuf,
    pub source_project_dir: PathBuf,
    pub source_miniprogram_dir: PathBuf,
}

#[derive(Debug, Clone)]
pub struct ShadowSyncStats {
    pub copied_files: usize,
    pub removed_files: usize,
    pub skipped_unchanged: usize,
    pub elapsed_ms: u64,
}

impl ShadowSync {
    pub fn init(project: &MiniProgramProject, shadow_root: impl AsRef<Path>, clean_first: bool) -> Result<(Self, ShadowSyncStats)> {
        Self::init_with_source(project, &project.miniprogram_dir, shadow_root, clean_first)
    }

    pub fn init_with_source(
        project: &MiniProgramProject,
        source_miniprogram_dir: impl AsRef<Path>,
        shadow_root: impl AsRef<Path>,
        clean_first: bool,
    ) -> Result<(Self, ShadowSyncStats)> {
        let start = Instant::now();
        let source_miniprogram_dir = source_miniprogram_dir.as_ref().to_path_buf();
        let shadow_root = shadow_root.as_ref().to_path_buf();
        let shadow_miniprogram_dir = shadow_root.clone();
        let is_in_place_dist = shadow_miniprogram_dir == project.miniprogram_dir;

        if clean_first && shadow_miniprogram_dir.exists() {
            let _ = fs::remove_dir_all(&shadow_miniprogram_dir);
        }

        fs::create_dir_all(&shadow_miniprogram_dir)
            .with_context(|| format!("Failed to create shadow dir {:?}", shadow_miniprogram_dir))?;

        if !is_in_place_dist {
            // If parent directory is itself a git repo, auto-add shadow dir to its .gitignore
            ensure_parent_gitignore(&shadow_root);

            // Sync project.config.json (with miniprogramRoot set to "./") and project.private.config.json
            let src_cfg = project.project_dir.join("project.config.json");
            if src_cfg.exists() {
                if let Ok(raw) = fs::read_to_string(&src_cfg) {
                    if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&raw) {
                        if let Some(obj) = json.as_object_mut() {
                            obj.insert("miniprogramRoot".to_string(), serde_json::Value::String("./".to_string()));
                            obj.remove("srcMiniprogramRoot");
                            if let Ok(override_appid) = std::env::var("WEAPP_SHADOW_APPID") {
                                let trimmed = override_appid.trim();
                                if !trimmed.is_empty() {
                                    obj.insert("appid".to_string(), serde_json::Value::String(trimmed.to_string()));
                                }
                            }
                        }
                        if let Ok(pretty) = serde_json::to_string_pretty(&json) {
                            let _ = fs::write(shadow_root.join("project.config.json"), pretty);
                        }
                    }
                }
            }
            let src_priv = project.project_dir.join("project.private.config.json");
            if src_priv.exists() {
                let _ = copy_if_changed(&src_priv, &shadow_root.join("project.private.config.json"));
            }
            // Auto-optimize dist-shadow/project.private.config.json for lag-free WeChat DevTools
            ensure_optimized_private_config(&shadow_root);
        } else if let Ok(override_appid) = std::env::var("WEAPP_SHADOW_APPID") {
            // in-place dist 模式：仅覆盖 dist/project.config.json 中的 appid，不改源码根目录的 project.config.json
            let trimmed = override_appid.trim();
            if !trimmed.is_empty() {
                let dist_cfg = shadow_root.join("project.config.json");
                let src_cfg = if dist_cfg.exists() {
                    dist_cfg.clone()
                } else {
                    project.project_dir.join("project.config.json")
                };
                if src_cfg.exists() {
                    if let Ok(raw) = fs::read_to_string(&src_cfg) {
                        if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&raw) {
                            if let Some(obj) = json.as_object_mut() {
                                obj.insert("appid".to_string(), serde_json::Value::String(trimmed.to_string()));
                            }
                            if let Ok(pretty) = serde_json::to_string_pretty(&json) {
                                let _ = fs::write(&dist_cfg, pretty);
                            }
                        }
                    }
                }
            }
        }

        let mut copied_files = 0usize;
        let mut skipped_unchanged = 0usize;
        let mut valid_rel_paths = std::collections::HashSet::new();

        if source_miniprogram_dir.exists() {
            for entry in WalkDir::new(&source_miniprogram_dir)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                let rel = match path.strip_prefix(&source_miniprogram_dir) {
                    Ok(r) => r,
                    Err(_) => continue,
                };
                if rel.to_string_lossy().ends_with(".DS_Store") {
                    continue;
                }
                valid_rel_paths.insert(rel.to_path_buf());
                let dst = shadow_miniprogram_dir.join(rel);
                if copy_if_changed(path, &dst)? {
                    copied_files += 1;
                } else {
                    skipped_unchanged += 1;
                }
            }
        }

        // Prune stale orphan files in shadow_miniprogram_dir that no longer exist in source dir
        // (skip pruning when source dir is initially empty so existing dist/ stays usable until first build)
        // 注意：project.config.json / project.private.config.json 属于项目身份元数据（微信开发者工具据此识别项目），
        // 它们不是构建产物，全量对齐时绝不能删除，否则 IDE 会报「项目身份已改变」。
        let mut removed_files = 0usize;
        if !valid_rel_paths.is_empty() {
            for entry in WalkDir::new(&shadow_miniprogram_dir)
                .into_iter()
                .filter_map(|e| e.ok())
            {
                let path = entry.path();
                if !path.is_file() {
                    continue;
                }
                if let Ok(rel) = path.strip_prefix(&shadow_miniprogram_dir) {
                    if !valid_rel_paths.contains(rel)
                        && !is_preserved_project_meta(rel)
                        && fs::remove_file(path).is_ok()
                    {
                        removed_files += 1;
                    }
                }
            }
        }

        let stats = ShadowSyncStats {
            copied_files,
            removed_files,
            skipped_unchanged,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };

        info!(
            "ShadowSync initialized at {:?}: copied={}, skipped_unchanged={}, elapsed={}ms",
            shadow_root, stats.copied_files, stats.skipped_unchanged, stats.elapsed_ms
        );

        Ok((
            Self {
                shadow_root,
                shadow_miniprogram_dir,
                source_project_dir: project.project_dir.clone(),
                source_miniprogram_dir,
            },
            stats,
        ))
    }

    /// 如果环境变量 WEAPP_SHADOW_APPID 非空，则覆写输出目录 project.config.json 中的 appid（不改源码根目录）
fn apply_appid_override(shadow_root: &Path) {
    let Ok(override_appid) = std::env::var("WEAPP_SHADOW_APPID") else {
        return;
    };
    let trimmed = override_appid.trim();
    if trimmed.is_empty() {
        return;
    }
    let cfg_path = shadow_root.join("project.config.json");
    if !cfg_path.exists() {
        return;
    }
    if let Ok(raw) = fs::read_to_string(&cfg_path) {
        if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&raw) {
            let current = json.get("appid").and_then(|v| v.as_str()).unwrap_or("");
            if current != trimmed {
                if let Some(obj) = json.as_object_mut() {
                    obj.insert("appid".to_string(), serde_json::Value::String(trimmed.to_string()));
                }
                if let Ok(pretty) = serde_json::to_string_pretty(&json) {
                    let _ = fs::write(&cfg_path, pretty);
                }
            }
        }
    }
}

/// Ensure every file currently in `source_miniprogram_dir` exists in `shadow_miniprogram_dir`.
    /// Guards against Taro CLI emptying `dist/` on startup before Webpack redirects output to temp.
    pub fn sync_missing(&self) -> usize {
        if !self.source_miniprogram_dir.exists() {
            return 0;
        }
        let mut restored = 0usize;
        for entry in WalkDir::new(&self.source_miniprogram_dir)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&self.source_miniprogram_dir) else {
                continue;
            };
            let rel_str = rel.to_string_lossy();
            if rel_str.ends_with(".DS_Store") || rel_str.ends_with(".map") {
                continue;
            }
            let dst = self.shadow_miniprogram_dir.join(rel);
            if !dst.exists() && sync_file_fast(path, &dst).is_ok() {
                restored += 1;
            }
        }
        Self::apply_appid_override(&self.shadow_root);
        restored
    }

    pub fn apply_batch(&self, diff: &FileBatchDiff) -> ShadowSyncStats {
        Self::apply_appid_override(&self.shadow_root);
        let start = Instant::now();
        let mut copied_files = 0usize;
        let mut removed_files = 0usize;
        let mut skipped_unchanged = diff.skipped_unchanged;

        // Sort so shared/sub-common chunks are written BEFORE page entry index.js files
        let mut ordered = diff.changed_files.clone();
        ordered.sort_by_key(|rel| {
            if rel.contains("sub-common/") || rel.contains("vendors") || rel.contains("common") {
                0
            } else {
                1
            }
        });

        for rel in &ordered {
            let src = self.source_miniprogram_dir.join(rel);
            let dst = self.shadow_miniprogram_dir.join(rel);
            if src.is_file() {
                match copy_if_changed(&src, &dst) {
                    Ok(true) => copied_files += 1,
                    Ok(false) => skipped_unchanged += 1,
                    Err(_) => {}
                }
            }
        }

        for rel in &diff.removed_files {
            let dst = self.shadow_miniprogram_dir.join(rel);
            if dst.exists() && fs::remove_file(&dst).is_ok() {
                removed_files += 1;
            }
        }

        let stats = ShadowSyncStats {
            copied_files,
            removed_files,
            skipped_unchanged,
            elapsed_ms: start.elapsed().as_millis() as u64,
        };

        if copied_files > 0 || removed_files > 0 {
            info!(
                "ShadowSync batch #{}: raw_events={} -> synced={} removed={} skipped={} ({}ms)",
                diff.batch_id,
                diff.raw_events,
                stats.copied_files,
                stats.removed_files,
                stats.skipped_unchanged,
                stats.elapsed_ms
            );
        }

        stats
    }
}

fn ensure_optimized_private_config(shadow_root: &Path) {
    let path = shadow_root.join("project.private.config.json");
    let mut json: serde_json::Value = fs::read_to_string(&path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));

    let setting = json
        .as_object_mut()
        .unwrap()
        .entry("setting")
        .or_insert_with(|| serde_json::json!({}));

    if let Some(obj) = setting.as_object_mut() {
        for (k, v) in [
            ("es6", false),
            ("enhance", false),
            ("postcss", false),
            ("minified", false),
            ("minifyWXSS", false),
            ("minifyWXML", false),
            ("checkSiteMap", false),
            ("autoAudits", false),
            ("compileHotReLoad", false),
            ("ignoreDevUnusedFiles", true),
        ] {
            obj.entry(k).or_insert(serde_json::Value::Bool(v));
        }
    }

    if let Ok(pretty) = serde_json::to_string_pretty(&json) {
        let _ = fs::write(&path, pretty);
    }
}

/// 项目身份元数据文件（微信开发者工具据此识别项目），全量对齐时永不删除
fn is_preserved_project_meta(rel: &Path) -> bool {
    matches!(
        rel.to_string_lossy().as_ref(),
        "project.config.json" | "project.private.config.json"
    )
}

fn ensure_parent_gitignore(shadow_root: &Path) {
    let Some(parent) = shadow_root.parent() else {
        return;
    };
    if !parent.join(".git").exists() {
        return;
    }
    let Some(name) = shadow_root.file_name().and_then(|n| n.to_str()) else {
        return;
    };
    let entry = format!("{}/", name);
    let gitignore = parent.join(".gitignore");
    let existing = fs::read_to_string(&gitignore).unwrap_or_default();
    if existing.lines().any(|l| l.trim() == entry || l.trim() == name) {
        return;
    }
    let prefix = if existing.is_empty() || existing.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let _ = fs::write(&gitignore, format!("{}{}{}\n", existing, prefix, entry));
}

fn is_static_asset(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "svg" | "ico" | "woff" | "woff2" | "ttf" | "eot" | "mp3" | "mp4" | "pdf")
    )
}

fn sync_file_fast(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    // For immutable static assets, use zero-copy hardlink (instant on NTFS & APFS, 0 extra disk space)
    if is_static_asset(src) {
        let _ = fs::remove_file(dst);
        if fs::hard_link(src, dst).is_ok() {
            return Ok(());
        }
    }
    // For code files, std::fs::copy uses APFS clonefile (CoW) on macOS and CopyFileExW on Windows
    // without sharing the inode (preserving debounce isolation when Webpack overwrites dist/ in-place)
    let _ = fs::remove_file(dst);
    fs::copy(src, dst)?;
    Ok(())
}

fn copy_if_changed(src: &Path, dst: &Path) -> Result<bool> {
    let src_meta = fs::metadata(src)?;
    if let Ok(dst_meta) = fs::metadata(dst) {
        if src_meta.len() == dst_meta.len() {
            if let (Ok(sm), Ok(dm)) = (src_meta.modified(), dst_meta.modified()) {
                if sm <= dm {
                    return Ok(false);
                }
            }
            let src_bytes = fs::read(src)?;
            if let Ok(dst_bytes) = fs::read(dst) {
                if blake3::hash(&src_bytes) == blake3::hash(&dst_bytes) {
                    return Ok(false);
                }
            }
            sync_file_fast(src, dst)?;
            return Ok(true);
        }
    }
    sync_file_fast(src, dst)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_full_alignment_preserves_project_identity_files() {
        let dir = tempdir().unwrap();
        let project_dir = dir.path();
        let dist = project_dir.join("dist");
        let temp_src = project_dir.join("temp-out");
        fs::create_dir_all(&dist).unwrap();
        fs::create_dir_all(&temp_src).unwrap();
        fs::write(
            project_dir.join("project.config.json"),
            r#"{"miniprogramRoot":"dist/"}"#,
        )
        .unwrap();

        // 本次构建产物
        fs::write(temp_src.join("app.json"), "{}").unwrap();
        fs::write(temp_src.join("app.js"), "App({})").unwrap();
        // dist 中已有的内容：一个旧产物 + 两个项目身份文件
        fs::write(dist.join("app.json"), "{}").unwrap();
        fs::write(dist.join("stale.js"), "old").unwrap();
        fs::write(
            dist.join("project.config.json"),
            r#"{"appid":"wxdev","miniprogramRoot":"./"}"#,
        )
        .unwrap();
        fs::write(dist.join("project.private.config.json"), r#"{"appid":"wxdev"}"#).unwrap();

        let project = MiniProgramProject::load(project_dir).unwrap();
        let (_sync, stats) = ShadowSync::init_with_source(&project, &temp_src, &dist, false).unwrap();

        assert!(stats.copied_files >= 1);
        assert_eq!(stats.removed_files, 1, "只应清理旧产物 stale.js");
        assert!(!dist.join("stale.js").exists());
        assert!(dist.join("app.js").exists());
        assert!(dist.join("project.config.json").exists(), "项目身份文件不能被清理");
        assert!(dist.join("project.private.config.json").exists(), "项目身份文件不能被清理");
    }
}
