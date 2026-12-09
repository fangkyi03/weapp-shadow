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

        let app_json_path = miniprogram_dir.join("app.json");
        let app_json: AppJson = if app_json_path.exists() {
            let content = fs::read_to_string(&app_json_path)
                .with_context(|| format!("Failed to read {:?}", app_json_path))?;
            serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse {:?}", app_json_path))?
        } else {
            AppJson::default()
        };

        let mut sub_packages: Vec<SubPackageInfo> = app_json
            .sub_packages
            .into_iter()
            .map(|sp| SubPackageInfo {
                root: sp.root.trim_matches('/').to_string(),
                name: sp.name,
                pages: sp.pages,
            })
            .collect();

        // Fallback: if dist/app.json doesn't exist yet (e.g. fresh checkout on Windows),
        // parse subPackages directly from src/app.config.{js,ts} so --lazy works on the very first run!
        if sub_packages.is_empty() {
            sub_packages = parse_subpackages_from_app_config(&project_dir);
        }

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

fn strip_js_comments(src: &str) -> String {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;
    let mut in_quote: Option<u8> = None;
    while i < len {
        let b = bytes[i];
        if let Some(q) = in_quote {
            out.push(b as char);
            if b == b'\\' && i + 1 < len {
                i += 1;
                out.push(bytes[i] as char);
            } else if b == q {
                in_quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'\'' || b == b'"' || b == b'`' {
            in_quote = Some(b);
            out.push(b as char);
            i += 1;
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        out.push(b as char);
        i += 1;
    }
    out
}

fn extract_quoted_strings(s: &str) -> Vec<String> {
    let mut res = Vec::new();
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\'' || c == '"' {
            let quote = c;
            let mut buf = String::new();
            while let Some(nc) = chars.next() {
                if nc == '\\' {
                    if let Some(esc) = chars.next() {
                        buf.push(esc);
                    }
                } else if nc == quote {
                    break;
                } else {
                    buf.push(nc);
                }
            }
            if !buf.is_empty() {
                res.push(buf);
            }
        }
    }
    res
}

fn parse_subpackages_from_app_config(project_dir: &Path) -> Vec<SubPackageInfo> {
    let candidates = [
        project_dir.join("src/app.config.js"),
        project_dir.join("src/app.config.ts"),
    ];
    let Some(raw) = candidates.iter().find_map(|p| fs::read_to_string(p).ok()) else {
        return Vec::new();
    };
    let clean = strip_js_comments(&raw);
    let Some(sp_pos) = clean.find("subPackages").or_else(|| clean.find("subpackages")) else {
        return Vec::new();
    };
    let rest = &clean[sp_pos..];
    let Some(arr_start) = rest.find('[') else {
        return Vec::new();
    };

    // Match outer `[ ... ]` for subPackages array
    let bytes = rest[arr_start..].as_bytes();
    let mut depth = 0i32;
    let mut arr_end = bytes.len();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'[' {
            depth += 1;
        } else if b == b']' {
            depth -= 1;
            if depth == 0 {
                arr_end = idx + 1;
                break;
            }
        }
    }
    let body = &rest[arr_start..arr_start + arr_end];

    let mut result = Vec::new();
    let b = body.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'{' {
            let obj_start = i;
            let mut odepth = 0i32;
            while i < b.len() {
                if b[i] == b'{' {
                    odepth += 1;
                } else if b[i] == b'}' {
                    odepth -= 1;
                    if odepth == 0 {
                        let obj_str = &body[obj_start..=i];
                        if let Some(r_pos) = obj_str.find("root") {
                            let root_strs = extract_quoted_strings(&obj_str[r_pos..]);
                            if let Some(root) = root_strs.into_iter().next() {
                                let pages = if let Some(p_pos) = obj_str.find("pages") {
                                    let p_rest = &obj_str[p_pos..];
                                    if let (Some(ps), Some(pe)) = (p_rest.find('['), p_rest.find(']')) {
                                        extract_quoted_strings(&p_rest[ps..=pe])
                                    } else {
                                        Vec::new()
                                    }
                                } else {
                                    Vec::new()
                                };
                                result.push(SubPackageInfo {
                                    root: root.trim_matches('/').to_string(),
                                    name: None,
                                    pages,
                                });
                            }
                        }
                        break;
                    }
                }
                i += 1;
            }
        }
        i += 1;
    }
    result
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
