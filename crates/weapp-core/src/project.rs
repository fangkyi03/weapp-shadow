use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ProjectConfig {
    pub appid: Option<String>,
    pub projectname: Option<String>,
    #[serde(rename = "miniprogramRoot")]
    pub miniprogram_root: Option<String>,
    #[serde(rename = "libVersion")]
    pub lib_version: Option<String>,
    #[serde(default)]
    pub setting: HashMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubPackageInfo {
    pub root: String,
    pub name: Option<String>,
    pub pages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MiniProgramProject {
    pub project_dir: PathBuf,
    pub miniprogram_dir: PathBuf,
    pub config: ProjectConfig,
    pub main_pages: Vec<String>,
    pub sub_packages: Vec<SubPackageInfo>,
}

#[derive(Debug, Deserialize, Default)]
struct AppJson {
    #[serde(default)]
    pages: Vec<String>,
    #[serde(rename = "subPackages", alias = "subpackages", default)]
    sub_packages: Vec<RawSubPackage>,
}

#[derive(Debug, Deserialize)]
struct RawSubPackage {
    root: String,
    name: Option<String>,
    #[serde(default)]
    pages: Vec<String>,
}

impl MiniProgramProject {
    pub fn load(project_dir: impl AsRef<Path>) -> Result<Self> {
        let project_dir = fs::canonicalize(project_dir.as_ref())
            .with_context(|| format!("Failed to resolve project dir: {:?}", project_dir.as_ref()))?;

        let config_path = project_dir.join("project.config.json");
        let mut config: ProjectConfig = if config_path.exists() {
            let content = fs::read_to_string(&config_path)
                .with_context(|| format!("Failed to read {:?}", config_path))?;
            serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse {:?}", config_path))?
        } else {
            ProjectConfig::default()
        };

        // Merge project.private.config.json (overrides project.config.json)
        let private_path = project_dir.join("project.private.config.json");
        if private_path.exists() {
            if let Ok(content) = fs::read_to_string(&private_path) {
                if let Ok(private_cfg) = serde_json::from_str::<ProjectConfig>(&content) {
                    if private_cfg.appid.is_some() {
                        config.appid = private_cfg.appid;
                    }
                    if private_cfg.projectname.is_some() {
                        config.projectname = private_cfg.projectname;
                    }
                    if private_cfg.miniprogram_root.is_some() {
                        config.miniprogram_root = private_cfg.miniprogram_root;
                    }
                    if private_cfg.lib_version.is_some() {
                        config.lib_version = private_cfg.lib_version;
                    }
                    for (k, v) in private_cfg.setting {
                        config.setting.insert(k, v);
                    }
                }
            }
        }

        let miniprogram_dir = match &config.miniprogram_root {
            Some(root) if !root.is_empty() => project_dir.join(root),
            _ => project_dir.clone(),
        };

        let app_json_path = if miniprogram_dir.join("app.json").exists() {
            miniprogram_dir.join("app.json")
        } else {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
            let key = project_dir.to_string_lossy();
            let ph = blake3::hash(key.as_bytes()).to_hex().to_string();
            PathBuf::from(home)
                .join(".weapp-shadow")
                .join("temp")
                .join(&ph[..8])
                .join("app.json")
        };
        let app_json: AppJson = if app_json_path.exists() {
            let content = fs::read_to_string(&app_json_path)
                .with_context(|| format!("Failed to read {:?}", app_json_path))?;
            serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse {:?}", app_json_path))?
        } else {
            AppJson::default()
        };

        let sub_packages = app_json
            .sub_packages
            .into_iter()
            .map(|sp| SubPackageInfo {
                root: sp.root.trim_matches('/').to_string(),
                name: sp.name,
                pages: sp.pages,
            })
            .collect();

        Ok(Self {
            project_dir,
            miniprogram_dir,
            config,
            main_pages: app_json.pages,
            sub_packages,
        })
    }

    /// Map a path relative to `miniprogram_dir` to its package key ("__main__" or subpackage root).
    pub fn resolve_package_for_rel_path(&self, rel_path: &str) -> String {
        let normalized = rel_path.replace('\\', "/");
        let normalized = normalized.trim_start_matches('/');
        for sp in &self.sub_packages {
            if normalized == sp.root || normalized.starts_with(&format!("{}/", sp.root)) {
                return sp.root.clone();
            }
        }
        "__main__".to_string()
    }

    pub fn all_package_keys(&self) -> Vec<String> {
        let mut keys = Vec::with_capacity(self.sub_packages.len() + 1);
        keys.push("__main__".to_string());
        for sp in &self.sub_packages {
            keys.push(sp.root.clone());
        }
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_project_load_and_private_override() {
        let dir = tempdir().unwrap();
        let dist = dir.path().join("dist");
        fs::create_dir_all(&dist).unwrap();

        fs::write(
            dir.path().join("project.config.json"),
            r#"{"miniprogramRoot":"dist/","appid":"wx123","libVersion":"2.19.0","setting":{"es6":true}}"#,
        )
        .unwrap();
        fs::write(
            dir.path().join("project.private.config.json"),
            r#"{"libVersion":"3.18.2","setting":{"es6":false}}"#,
        )
        .unwrap();
        fs::write(
            dist.join("app.json"),
            r#"{"pages":["pages/index/index"],"subPackages":[{"root":"pages/MyScreens","pages":["Coupon/index"]}]}"#,
        )
        .unwrap();

        let proj = MiniProgramProject::load(dir.path()).unwrap();
        assert_eq!(proj.config.lib_version.as_deref(), Some("3.18.2"));
        assert_eq!(proj.config.setting.get("es6").and_then(|v| v.as_bool()), Some(false));
        assert_eq!(proj.resolve_package_for_rel_path("pages/MyScreens/Coupon/index.js"), "pages/MyScreens");
        assert_eq!(proj.resolve_package_for_rel_path("pages/index/index.js"), "__main__");
    }
}
