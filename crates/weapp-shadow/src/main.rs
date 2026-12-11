use anyhow::{bail, Context, Result};
use clap::Parser;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers, MouseEventKind},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use parking_lot::Mutex;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Gauge, Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState, Wrap},
    Terminal,
};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::EnvFilter;
use weapp_core::{MiniProgramProject, ShadowSync, WatcherConfig, WatcherHandle};

#[derive(Parser, Debug)]
#[command(
    name = "weapp-shadow",
    about = "WeApp Shadow — 微信开发者工具防卡顿镜像代理（支持独立监听或包装 taro build 命令）",
    after_help = "常用子命令:\n  ws build [构建命令]   全量打包所有分包（关闭懒编译、非交互输出、透传构建退出码，适合 CI）\n  ws doctor             环境体检\n\n示例:\n  ws build npm run build:weapp\n  ws build              # 自动读取 package.json 中的 build:weapp / build:mp-weixin / build 脚本\n  ws -f build npm run build:weapp   # 选项需写在 build 之前，build 后的参数会原样传给构建命令"
)]
struct Args {
    /// 防抖合并窗口（毫秒）
    #[arg(long, default_value_t = 150)]
    debounce_ms: u64,

    /// 仅打印镜像路径并退出
    #[arg(long, default_value_t = false)]
    print_path_only: bool,

    /// 清理微信开发者工具缓存与日志（保留登录态、项目列表与基础库）
    #[arg(short = 'c', long, default_value_t = false)]
    clean_ide_cache: bool,

    /// 关闭默认清理 IDE 缓存（ws 快捷模式下有效）
    #[arg(long, default_value_t = false)]
    no_clean: bool,

    /// 自动拉起微信开发者工具打开 dist-shadow
    #[arg(short = 'o', long, default_value_t = false)]
    open: bool,

    /// 关闭默认自动拉起 IDE（ws 快捷模式下有效）
    #[arg(long, default_value_t = false)]
    no_open: bool,

    /// 零风险 Turbo 加速模式（运行时自动注入 Rust SWC + 轻量 SourceMap）
    #[arg(short = 'f', long, default_value_t = false)]
    fast: bool,

    /// 关闭默认 Turbo 加速（ws 快捷模式下有效）
    #[arg(long, default_value_t = false)]
    no_fast: bool,

    /// 按需分包懒编译模式（主包与 TabBar 正常编译，未访问分包先用占位壳顶替，点到再编）
    #[arg(short = 'l', long, default_value_t = false)]
    lazy: bool,

    /// 关闭默认按需分包懒编译（ws 快捷模式下有效）
    #[arg(long, default_value_t = false)]
    no_lazy: bool,

    /// 清空已记住的按需分包列表（~/.weapp-shadow/lazy-config.json）
    #[arg(short = 'r', long, default_value_t = false)]
    reset: bool,

    /// 覆盖 project.config.json 中的 appid（例如测试环境 appid）
    #[arg(long)]
    appid: Option<String>,

    /// 显示底层详细调试日志
    #[arg(short, long, default_value_t = false)]
    verbose: bool,

    /// 项目路径（独立模式）或要包装执行的命令（如: taro build --type weapp --watch）；也支持子命令 build（全量打包所有分包，适合 CI）
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    rest: Vec<String>,
}

#[derive(Default)]
struct DashboardState {
    shadow_name: String,
    init_files: usize,
    turbo_status: String,
    lazy_info: String,
    build_start: Option<std::time::Instant>,
    first_compile_secs: Option<f64>,
    last_hot_compile: String,
    sync_seq: u64,
    total_raw_events: usize,
    total_synced: usize,
    last_sync_ms: u64,
    last_sync_time: String,
    last_changed: Vec<String>,
    last_removed: Vec<String>,
    ide_opened: bool,
    build_lines: Vec<String>,
    scroll_offset: usize,
    auto_follow: bool,
}

fn deterministic_shadow_dir(canonical_project: &Path) -> Result<PathBuf> {
    Ok(canonical_project.join("dist-shadow"))
}

fn deterministic_temp_dir(canonical_project: &Path) -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
    PathBuf::from(home)
        .join(".weapp-shadow")
        .join("temp")
        .join(project_hash(canonical_project))
}

fn project_hash(project_dir: &Path) -> String {
    let key = project_dir.to_string_lossy();
    let h = blake3::hash(key.as_bytes()).to_hex().to_string();
    h[..8].to_string()
}

/// 将 `--appid` 透传给输出目录：设置 WEAPP_SHADOW_APPID 并写入被 gitignore 的 project.private.config.json
/// （绝不修改源码 project.config.json）
fn apply_appid_arg(project: &MiniProgramProject, appid: Option<&str>) {
    let Some(trimmed) = appid.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    std::env::set_var("WEAPP_SHADOW_APPID", trimmed);
    let priv_cfg = project.project_dir.join("project.private.config.json");
    let mut json = if priv_cfg.exists() {
        std::fs::read_to_string(&priv_cfg)
            .ok()
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .unwrap_or_else(|| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if let Some(obj) = json.as_object_mut() {
        obj.insert("appid".to_string(), serde_json::Value::String(trimmed.to_string()));
    }
    if let Ok(pretty) = serde_json::to_string_pretty(&json) {
        let _ = std::fs::write(&priv_cfg, pretty);
    }
}

/// 将 turbo-hook（输出重定向到 temp 目录、SWC/缓存等加速）注入到 NODE_OPTIONS
fn apply_node_hook_env(cmd: &mut tokio::process::Command, extra_flags: Option<&str>) {
    if let Ok(hook_path) = ensure_turbo_hook_script() {
        let mut existing = std::env::var("NODE_OPTIONS").unwrap_or_default();
        if let Some(flag) = extra_flags {
            let already = existing
                .split_whitespace()
                .any(|part| part.trim_matches('"') == flag);
            if !already {
                existing = if existing.is_empty() {
                    flag.to_string()
                } else {
                    format!("{} {}", existing, flag)
                };
            }
        }
        let hook_str = hook_path.to_string_lossy().replace('\\', "/");
        let require_flag = if hook_str.contains(' ') {
            format!("--require \"{}\"", hook_str)
        } else {
            format!("--require {}", hook_str)
        };
        let new_opts = if existing.is_empty() {
            require_flag
        } else {
            format!("{} {}", existing, require_flag)
        };
        cmd.env("NODE_OPTIONS", new_opts);
    }
}

/// Node 17+ 默认使用 OpenSSL 3，启用 Webpack 持久化缓存后 babel-loader / webpack 的 md4 会报
/// `digital envelope routines::unsupported`，需要 `--openssl-legacy-provider`。
fn node_legacy_openssl_flag(fast: bool) -> Option<String> {
    if !fast {
        return None;
    }
    let out = std::process::Command::new("node")
        .arg("--version")
        .output()
        .ok()?;
    let version = String::from_utf8_lossy(&out.stdout);
    let major: u32 = version
        .trim()
        .trim_start_matches('v')
        .split('.')
        .next()?
        .parse()
        .ok()?;
    (major >= 17).then(|| "--openssl-legacy-provider".to_string())
}

/// 解析 `ws build` 要执行的构建命令：优先使用显式传入的命令，否则从 package.json 自动推断。
fn resolve_build_command(rest: &[String]) -> Result<(String, Vec<String>)> {
    if !rest.is_empty() {
        return Ok((rest[0].clone(), rest[1..].to_vec()));
    }

    let cwd = std::env::current_dir()?;
    let pkg_path = cwd.join("package.json");
    if !pkg_path.exists() {
        bail!(
            "当前目录未找到 package.json，无法自动推断构建命令；请显式传入，例如: ws build npm run build:weapp"
        );
    }
    let txt = std::fs::read_to_string(&pkg_path)
        .with_context(|| format!("Failed to read {:?}", pkg_path))?;
    let json: serde_json::Value = serde_json::from_str(&txt)
        .with_context(|| format!("Failed to parse {:?}", pkg_path))?;
    let scripts = json.get("scripts").and_then(|v| v.as_object());

    // 小程序构建脚本的优先级：Taro → uni-app → 通用生产构建 → 通用 build
    let candidates = [
        "build:weapp",
        "build:mp-weixin",
        "build:prod",
        "build:production",
        "build",
    ];
    let picked = candidates.iter().find(|name| {
        scripts
            .map(|s| s.contains_key(**name))
            .unwrap_or(false)
    });

    match picked {
        Some(script) => {
            let npm = if cfg!(target_os = "windows") { "npm.cmd" } else { "npm" };
            println!("  \x1b[92m✓\x1b[0m 未指定构建命令，自动使用 package.json 脚本: {script}");
            Ok((npm.to_string(), vec!["run".to_string(), (*script).to_string()]))
        }
        None => bail!(
            "package.json 中未找到 build:weapp / build:mp-weixin / build 脚本；请显式传入构建命令，例如: ws build npm run build:weapp"
        ),
    }
}

/// 把本次构建期间新写入的文件从 `src` 递归复制到 `dst`（保留目录结构）。
/// 用于把 Taro 输出到临时目录外的 `static/` 图片回收进项目目录，同时避免带入其他构建的旧文件。
fn copy_recent_files(
    src: &Path,
    dst: &Path,
    since: std::time::SystemTime,
) -> Result<usize> {
    let since = since
        .checked_sub(Duration::from_secs(5))
        .unwrap_or(since);
    let mut copied = 0usize;
    let mut stack = vec![src.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let Ok(rel) = path.strip_prefix(src) else {
                continue;
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                stack.push(path);
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            let is_recent = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| t >= since)
                .unwrap_or(false);
            if !is_recent {
                continue;
            }
            let target = dst.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::copy(&path, &target)?;
            copied += 1;
        }
    }
    Ok(copied)
}

/// `ws build`：全量打包所有分包（关闭懒编译），非交互执行并透传退出码，适合 CI。
async fn run_full_build(args: &Args, program: String, cmd_args: Vec<String>) -> Result<i32> {
    let cwd = std::env::current_dir()?;
    let project = Arc::new(MiniProgramProject::load(&cwd)?);
    let temp_dir = deterministic_temp_dir(&project.project_dir);
    let output_dir = project.miniprogram_dir.clone();
    // 输出目录等于项目根目录时，最终产物对齐会清理「不在构建产物中」的文件（可能误删源码），直接拒绝
    if output_dir == project.project_dir {
        bail!("project.config.json 未配置 miniprogramRoot（构建输出目录等于项目根目录），为避免误删源码已终止全量打包");
    }
    // 全量打包每次从干净的临时目录开始，避免上一次构建的残留产物混入本次打包结果
    if temp_dir.exists() {
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
    std::fs::create_dir_all(&temp_dir)?;
    let build_started = std::time::SystemTime::now();

    apply_appid_arg(&project, args.appid.as_deref());

    let full_cmd = if cmd_args.is_empty() {
        program.clone()
    } else {
        format!("{} {}", program, cmd_args.join(" "))
    };
    println!();
    println!("⚡ WeApp Shadow 全量打包（编译所有分包）");
    println!("  项目目录 : {}", project.project_dir.display());
    println!("  构建产物 : {}  →  {}", temp_dir.display(), output_dir.display());
    println!("  构建命令 : {}", full_cmd);
    println!("  懒编译   : 关闭（全量编译所有分包）");
    println!();

    let (shadow, stats) =
        ShadowSync::init_with_source(&project, &temp_dir, &output_dir, args.reset)?;
    let shadow = Arc::new(shadow);
    if stats.copied_files > 0 || stats.removed_files > 0 {
        println!(
            "  \x1b[92m✓\x1b[0m 构建前产物对齐: 同步 {} 个 / 清理 {} 个 / 跳过未变 {} 个",
            stats.copied_files, stats.removed_files, stats.skipped_unchanged
        );
    }

    let watcher_cfg = WatcherConfig {
        debounce_ms: args.debounce_ms,
        ..Default::default()
    };
    let watcher = WatcherHandle::start_on_dir(
        Arc::clone(&project),
        temp_dir.clone(),
        Some(output_dir.clone()),
        watcher_cfg,
    )?;
    let mut rx = watcher.tx.subscribe();
    let shadow_watch = Arc::clone(&shadow);
    let watch_task = tokio::spawn(async move {
        while let Ok(diff) = rx.recv().await {
            let _ = shadow_watch.apply_batch(&diff);
        }
    });

    #[cfg(target_os = "windows")]
    let mut child_cmd = {
        let mut c = tokio::process::Command::new("cmd");
        c.arg("/C").arg(&program).args(&cmd_args);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut child_cmd = {
        let mut c = tokio::process::Command::new(&program);
        c.args(&cmd_args);
        c
    };

    child_cmd.current_dir(&project.project_dir);
    child_cmd.env("WEAPP_SHADOW_PROJ_HASH", project_hash(&project.project_dir));
    child_cmd.env("WEAPP_SHADOW_TEMP_OUT", &temp_dir);
    child_cmd.env("WEAPP_SHADOW_FAST", if args.fast { "1" } else { "0" });
    // 显式关闭懒编译，避免 CI 机器继承到 WEAPP_SHADOW_LAZY=1 后打出占位壳
    child_cmd.env("WEAPP_SHADOW_LAZY", "0");
    if args.fast {
        let threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        child_cmd.env("UV_THREADPOOL_SIZE", threads.to_string());
        child_cmd.env("RAYON_NUM_THREADS", threads.to_string());
    }
    let build_cache_on =
        std::env::var("WEAPP_SHADOW_BUILD_CACHE").ok().as_deref() == Some("1");
    let legacy_flag = node_legacy_openssl_flag(args.fast && build_cache_on);
    apply_node_hook_env(&mut child_cmd, legacy_flag.as_deref());

    let mut child = child_cmd
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("Failed to launch build command: {}", full_cmd))?;

    let status = child.wait().await.context("构建进程执行失败")?;

    // 等待 watcher 把最后一批产物镜像到输出目录，再做一次全量对齐（补齐事件丢失 / 快速连续写入）
    let settle_ms = args.debounce_ms.saturating_add(400);
    tokio::time::sleep(Duration::from_millis(settle_ms)).await;
    watch_task.abort();
    drop(watcher);

    if status.success() {
        tokio::time::sleep(Duration::from_millis(80)).await;
        let (_, final_stats) = ShadowSync::init_with_source(&project, &temp_dir, &output_dir, false)?;
        println!();
        println!(
            "  \x1b[92m✓\x1b[0m \x1b[32m全量打包完成：{} 个产物已输出到 {}\x1b[0m",
            final_stats.copied_files + final_stats.skipped_unchanged,
            output_dir.display()
        );
        // Taro 生产构建把图片输出到「输出目录的上一级 / static/images」。输出被重定向到临时目录后，
        // 图片实际落在 ~/.weapp-shadow/temp/static，需要回收进项目的 static/（CI 会从这里上传 OBS）。
        if let Some(temp_parent) = temp_dir.parent() {
            let src_static = temp_parent.join("static");
            if src_static.is_dir() {
                let dst_static = project.project_dir.join("static");
                match copy_recent_files(&src_static, &dst_static, build_started) {
                    Ok(n) if n > 0 => println!(
                        "  \x1b[92m✓\x1b[0m 静态图片 {} 个已回收同步到 {}",
                        n,
                        dst_static.display()
                    ),
                    Ok(_) => {}
                    Err(e) => println!(
                        "  \x1b[93m!\x1b[0m 静态图片回收失败（不影响代码包）: {}",
                        e
                    ),
                }
            }
        }
        Ok(0)
    } else {
        println!();
        println!(
            "  \x1b[91m✗\x1b[0m 构建失败（退出码 {:?}），已跳过最终产物对齐",
            status.code()
        );
        Ok(status.code().unwrap_or(1))
    }
}

async fn spawn_lazy_activation_server(
    project: Arc<MiniProgramProject>,
    cfg_path: PathBuf,
    dash: Arc<Mutex<DashboardState>>,
) -> Option<u16> {
    // Prefer a deterministic port per project (keeps Webpack disk cache valid across restarts),
    // falling back to an OS-assigned free port if already in use.
    let key = project.project_dir.to_string_lossy();
    let hash_bytes = blake3::hash(key.as_bytes());
    let preferred_port = 3721u16 + (u16::from_be_bytes([hash_bytes.as_bytes()[0], hash_bytes.as_bytes()[1]]) % 10000);
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", preferred_port)).await {
        Ok(l) => l,
        Err(_) => tokio::net::TcpListener::bind("127.0.0.1:0").await.ok()?,
    };
    let port = listener.local_addr().ok()?.port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let proj = Arc::clone(&project);
            let cfg_p = cfg_path.clone();
            let d = Arc::clone(&dash);
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let mut body = String::new();
                if let Some(first_line) = req.lines().next() {
                    if let Some(path_part) = first_line.split_whitespace().nth(1) {
                        if path_part.starts_with("/status") {
                            let seq = d.lock().sync_seq;
                            body = format!("{{\"ok\":true,\"sync_seq\":{}}}", seq);
                        } else if let Some(q_idx) = path_part.find("page=") {
                            let raw_page = &path_part[q_idx + 5..];
                            let raw_page = raw_page.split('&').next().unwrap_or(raw_page);
                            let page = raw_page.replace("%2F", "/").replace("%2f", "/");
                            let pkg = proj.resolve_package_for_rel_path(&page);
                            let base_seq = d.lock().sync_seq;
                            if let Ok(txt) = std::fs::read_to_string(&cfg_p) {
                                if let Ok(mut json) = serde_json::from_str::<serde_json::Value>(&txt) {
                                    let mut changed = false;
                                    // Page-level activation: only activate the requested page, keeping sibling pages in the same subpackage lazy
                                    if let Some(obj) = json.as_object_mut() {
                                        let arr = obj
                                            .entry("activePages")
                                            .or_insert_with(|| serde_json::json!([]));
                                        if let Some(a) = arr.as_array_mut() {
                                            if !a.iter().any(|v| v.as_str() == Some(page.as_str())) {
                                                a.push(serde_json::Value::String(page.clone()));
                                                changed = true;
                                            }
                                        }
                                    }
                                    if changed {
                                        let _ = std::fs::write(
                                            &cfg_p,
                                            serde_json::to_string_pretty(&json).unwrap_or_default(),
                                        );
                                        let total_sp = json.get("subPages").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
                                        let active_roots: std::collections::HashSet<&str> = json
                                            .get("active")
                                            .and_then(|v| v.as_array())
                                            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                                            .unwrap_or_default();
                                        let active_pages: std::collections::HashSet<&str> = json
                                            .get("activePages")
                                            .and_then(|v| v.as_array())
                                            .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                                            .unwrap_or_default();
                                        let active_cnt = json
                                            .get("subPages")
                                            .and_then(|v| v.as_array())
                                            .map(|a| {
                                                a.iter()
                                                    .filter(|item| {
                                                        let r = item.get("root").and_then(|x| x.as_str()).unwrap_or("");
                                                        let p = item.get("page").and_then(|x| x.as_str()).unwrap_or("");
                                                        active_roots.contains(r) || active_pages.contains(p)
                                                    })
                                                    .count()
                                            })
                                            .unwrap_or(0);
                                        d.lock().lazy_info = format!("已激活 {}/{} 分包页", active_cnt, total_sp);
                                    }
                                    // Always touch the requested page file in src/
                                    let mut touched = false;
                                    for ext in ["jsx", "tsx", "js", "ts"] {
                                        let candidate = proj.project_dir.join("src").join(format!("{}.{}", page, ext));
                                        if candidate.exists() {
                                            if let Ok(bytes) = std::fs::read(&candidate) {
                                                let _ = std::fs::write(&candidate, bytes);
                                                touched = true;
                                            }
                                            break;
                                        }
                                    }
                                    let mut st = d.lock();
                                    st.build_lines.push(format!(
                                        "[weapp-shadow lazy] 已按需激活页面: {} (分包: {}, touch={})",
                                        page, pkg, touched
                                    ));
                                }
                            }
                            body = format!("{{\"ok\":true,\"package\":\"{}\",\"base_seq\":{}}}", pkg, base_seq);
                        }
                    }
                }
                if body.is_empty() {
                    body = "{\"ok\":true}".to_string();
                }
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nAccess-Control-Allow-Origin: *\r\nContent-Length: {}\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
        }
    });
    Some(port)
}

fn ensure_lazy_assets(project: &MiniProgramProject) -> Result<(PathBuf, PathBuf, usize, usize)> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
    let dir = PathBuf::from(home).join(".weapp-shadow");
    std::fs::create_dir_all(&dir)?;

    let loader_path = dir.join("lazy-loader.cjs");
    let loader_code = r#"
const fs = require('fs');
const os = require('os');
const path = require('path');

const STUB_CODE = `
import React from 'react';
import { View, Text } from '@tarojs/components';
export default function WeappShadowLazyStub() {
  React.useEffect(() => {
    let timer = null;
    try {
      const pages = typeof getCurrentPages === 'function' ? getCurrentPages() : [];
      const cur = pages[pages.length - 1];
      const route = cur && cur.route ? cur.route : '';
      const opts = (cur && cur.options) || {};
      const qs = Object.keys(opts).map(k => k + '=' + encodeURIComponent(opts[k])).join('&');
      const fullUrl = '/' + route + (qs ? '?' + qs : '');
      if (route && typeof wx !== 'undefined' && wx.request) {
        try {
          if (wx.setStorageSync) {
            wx.setStorageSync('__WEAPP_SHADOW_PENDING_ROUTE__', { url: fullUrl, ts: Date.now() });
          }
        } catch (_) {}
        wx.request({
          url: 'http://127.0.0.1:__WEAPP_SHADOW_PORT__/activate?page=' + encodeURIComponent(route),
          method: 'GET',
          success(res) {
            const baseSeq = (res && res.data && typeof res.data.base_seq === 'number') ? res.data.base_seq : 0;
            timer = setInterval(() => {
              wx.request({
                url: 'http://127.0.0.1:__WEAPP_SHADOW_PORT__/status',
                method: 'GET',
                success(st) {
                  if (st && st.data && st.data.sync_seq > baseSeq) {
                    clearInterval(timer);
                    try { if (wx.removeStorageSync) wx.removeStorageSync('__WEAPP_SHADOW_PENDING_ROUTE__'); } catch (_) {}
                    wx.redirectTo({ url: fullUrl });
                  }
                }
              });
            }, 400);
          }
        });
      }
    } catch (_) {}
    return () => { if (timer) clearInterval(timer); };
  }, []);
  return React.createElement(
    View,
    { style: { padding: '160rpx 40rpx', textAlign: 'center', color: '#07c160', fontSize: '30rpx' } },
    React.createElement(Text, null, '⚡ WeApp Shadow 正在按需编译本分包，请稍候...')
  );
}
`;

let cachedCfg = null;
let cachedCfgMtime = 0;

function loadLazyConfig(cfgPath) {
  try {
    const stat = fs.statSync(cfgPath);
    if (cachedCfg && stat.mtimeMs === cachedCfgMtime) {
      return cachedCfg;
    }
    const parsed = JSON.parse(fs.readFileSync(cfgPath, 'utf8'));
    const subPages = parsed.subPages || [];
    const activeRoots = new Set(parsed.active || []);
    const activePages = new Set(parsed.activePages || []);
    const pageSet = new Set();
    for (const item of subPages) {
      if (!activeRoots.has(item.root) && !activePages.has(item.page)) {
        pageSet.add('/src/' + item.page);
      }
    }
    cachedCfg = { pageSet };
    cachedCfgMtime = stat.mtimeMs;
    return cachedCfg;
  } catch (_) {
    return null;
  }
}

const RESTORE_SNIPPET = `
;(function __weappShadowRestorePendingRoute() {
  try {
    if (typeof wx === 'undefined' || !wx.getStorageSync) return;
    const pending = wx.getStorageSync('__WEAPP_SHADOW_PENDING_ROUTE__');
    if (pending && pending.url && (Date.now() - pending.ts) < 30000) {
      wx.removeStorageSync('__WEAPP_SHADOW_PENDING_ROUTE__');
      setTimeout(function () {
        wx.navigateTo({
          url: pending.url,
          fail: function () {
            wx.redirectTo({
              url: pending.url,
              fail: function () { wx.switchTab({ url: pending.url }); }
            });
          }
        });
      }, 350);
    }
  } catch (_) {}
})();
`;

module.exports = function weappShadowLazyLoader(source) {
  const cfgPath = process.env.WEAPP_SHADOW_LAZY_CFG || path.join(os.homedir(), '.weapp-shadow', 'lazy-config.json');
  const rp = String(this.resourcePath || '').replace(/\\/g, '/');
  if (!rp.includes('/src/') || rp.endsWith('.config.js') || rp.endsWith('.config.ts')) {
    return source;
  }
  if (/\/src\/app\.[tj]sx?$/i.test(rp)) {
    return source + '\n' + RESTORE_SNIPPET;
  }
  const cfg = loadLazyConfig(cfgPath);
  if (!cfg || cfg.pageSet.size === 0) return source;
  const noExt = rp.replace(/\.[tj]sx?$/i, '');
  const srcIdx = noExt.indexOf('/src/');
  if (srcIdx !== -1 && cfg.pageSet.has(noExt.slice(srcIdx))) {
    this.addDependency(cfgPath);
    const port = process.env.WEAPP_SHADOW_LAZY_PORT || '3721';
    return STUB_CODE.replace(/__WEAPP_SHADOW_PORT__/g, port);
  }
  return source;
};
"#;
    std::fs::write(&loader_path, loader_code.trim_start())?;

    let proj_key = project.project_dir.to_string_lossy().to_string();
    let proj_hash = blake3::hash(proj_key.as_bytes()).to_hex().to_string();
    let cfg_path = dir.join(format!("lazy-{}.json", &proj_hash[..8]));
    let mut sub_pages = Vec::new();
    let mut initial_active: Vec<String> = Vec::new();
    let mut initial_active_pages: Vec<String> = Vec::new();

    // Restore previously activated roots & pages for this project (cleared only via -r / --reset)
    let valid_roots: std::collections::HashSet<&str> =
        project.sub_packages.iter().map(|sp| sp.root.as_str()).collect();
    if let Ok(existing_txt) = std::fs::read_to_string(&cfg_path) {
        if let Ok(existing_json) = serde_json::from_str::<serde_json::Value>(&existing_txt) {
            if let Some(arr) = existing_json.get("active").and_then(|v| v.as_array()) {
                for v in arr {
                    if let Some(root) = v.as_str() {
                        if valid_roots.contains(root) && !initial_active.iter().any(|r| r == root) {
                            initial_active.push(root.to_string());
                        }
                    }
                }
            }
            if let Some(arr) = existing_json.get("activePages").and_then(|v| v.as_array()) {
                for v in arr {
                    if let Some(p) = v.as_str() {
                        if !initial_active_pages.iter().any(|x| x == p) {
                            initial_active_pages.push(p.to_string());
                        }
                    }
                }
            }
        }
    }

    for sp in &project.sub_packages {
        // Keep async subpackages active from startup so TabBar async components render immediately
        if sp.root.to_lowercase().contains("async") && !initial_active.contains(&sp.root) {
            initial_active.push(sp.root.clone());
        }
        for p in &sp.pages {
            sub_pages.push(serde_json::json!({
                "root": sp.root,
                "page": format!("{}/{}", sp.root, p)
            }));
        }
    }
    let total_sub_pages = sub_pages.len();
    let active_sub_pages = sub_pages
        .iter()
        .filter(|item| {
            let r = item.get("root").and_then(|x| x.as_str()).unwrap_or("");
            let p = item.get("page").and_then(|x| x.as_str()).unwrap_or("");
            initial_active.iter().any(|x| x == r) || initial_active_pages.iter().any(|x| x == p)
        })
        .count();
    let cfg_json = serde_json::json!({
        "project": proj_key,
        "subPages": sub_pages,
        "active": initial_active,
        "activePages": initial_active_pages
    });
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&cfg_json)?)?;
    Ok((loader_path, cfg_path, active_sub_pages, total_sub_pages))
}

fn ensure_turbo_hook_script() -> Result<PathBuf> {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| std::env::temp_dir().to_string_lossy().to_string());
    let dir = PathBuf::from(home).join(".weapp-shadow");
    std::fs::create_dir_all(&dir)?;
    let hook_path = dir.join("turbo-hook.cjs");
    let linaria_fast_path = dir.join("linaria-fast-loader.cjs");
    let linaria_fast_script = r#"
module.exports = function weappShadowLinariaFastLoader(source, inputSourceMap) {
  if (typeof source === 'string' && !source.includes('linaria')) {
    return this.callback(null, source, inputSourceMap);
  }
  const realPath = global.__weappShadowRealLinariaLoader;
  if (!realPath) {
    return this.callback(null, source, inputSourceMap);
  }
  const mod = require(realPath);
  const realLoader = typeof mod === 'function' ? mod : mod && mod.default;
  if (typeof realLoader !== 'function') {
    return this.callback(null, source, inputSourceMap);
  }
  return realLoader.call(this, source, inputSourceMap);
};
"#;
    std::fs::write(&linaria_fast_path, linaria_fast_script.trim_start())?;
    let script = r#"
const Module = require('module');
const os = require('os');
const path = require('path');
const origLoad = Module._load;

function resolveSwcLoader() {
  const globalSwc = path.join(os.homedir(), '.weapp-shadow', 'swc', 'node_modules');
  try {
    return require.resolve('swc-loader', { paths: [process.cwd(), globalSwc] });
  } catch (_) {
    return null;
  }
}

function resolveThreadLoader() {
  // On Windows, thread-loader worker IPC + Defender scanning often stalls or slows down builds
  if (process.platform === 'win32' && process.env.WEAPP_SHADOW_WIN_THREAD !== '1') {
    return null;
  }
  const globalSwc = path.join(os.homedir(), '.weapp-shadow', 'swc', 'node_modules');
  try {
    return require.resolve('thread-loader', { paths: [process.cwd(), globalSwc] });
  } catch (_) {
    return null;
  }
}

function makeThreadUse(threadLoaderPath, isDev) {
  const cpus = os.cpus().length || 4;
  const isWin = process.platform === 'win32';
  const workers = isWin
    ? Math.min(Math.max(Math.floor(cpus / 2), 2), 4)
    : Math.min(Math.max(cpus - 2, 2), 6);
  return {
    loader: threadLoaderPath,
    options: {
      workers,
      workerParallelJobs: 50,
      poolTimeout: isDev ? Infinity : 2000
    }
  };
}

function isAutoprefixerPlugin(p) {
  if (!p) return false;
  if (typeof p === 'string') return p.includes('autoprefixer');
  if (Array.isArray(p)) return typeof p[0] === 'string' && p[0].includes('autoprefixer');
  if (typeof p === 'object' || typeof p === 'function') {
    return p.postcssPlugin === 'autoprefixer';
  }
  return false;
}

function stripAutoprefixerFromPostcss(u) {
  if (!u || typeof u !== 'object' || !u.options) return 0;
  let stripped = 0;
  const opts = u.options;
  if (opts.postcssOptions && typeof opts.postcssOptions === 'function') {
    const origFn = opts.postcssOptions;
    opts.postcssOptions = function () {
      const res = origFn.apply(this, arguments);
      if (res && Array.isArray(res.plugins)) {
        res.plugins = res.plugins.filter((p) => !isAutoprefixerPlugin(p));
      }
      return res;
    };
    stripped++;
  } else if (opts.postcssOptions && Array.isArray(opts.postcssOptions.plugins)) {
    const before = opts.postcssOptions.plugins.length;
    opts.postcssOptions.plugins = opts.postcssOptions.plugins.filter((p) => !isAutoprefixerPlugin(p));
    if (opts.postcssOptions.plugins.length < before) stripped++;
  }
  if (Array.isArray(opts.plugins)) {
    const before = opts.plugins.length;
    opts.plugins = opts.plugins.filter((p) => !isAutoprefixerPlugin(p));
    if (opts.plugins.length < before) stripped++;
  }
  return stripped;
}

function makeSwcUse(swcLoaderPath) {
  return {
    loader: swcLoaderPath,
    options: {
      jsc: {
        parser: { syntax: 'typescript', tsx: true, decorators: true, dynamicImport: true },
        transform: { react: { runtime: 'automatic' } },
        target: 'es2017'
      },
      sourceMaps: false
    }
  };
}

function enableBabelCache(u) {
  if (typeof u === 'string') {
    return { loader: u, options: { cacheDirectory: true, cacheCompression: false } };
  }
  if (u && typeof u === 'object') {
    u.options = Object.assign({}, u.options || {}, {
      cacheDirectory: true,
      cacheCompression: false
    });
    return u;
  }
  return u;
}

function replaceBabelWithSwc(rules, swcLoaderPath, threadLoaderPath, isDev, stats) {
  if (!Array.isArray(rules)) return 0;
  let patched = 0;
  const extraRules = [];

  for (const rule of rules) {
    if (!rule || typeof rule !== 'object') continue;
    if (Array.isArray(rule.oneOf)) patched += replaceBabelWithSwc(rule.oneOf, swcLoaderPath, threadLoaderPath, isDev, stats);
    if (Array.isArray(rule.rules)) patched += replaceBabelWithSwc(rule.rules, swcLoaderPath, threadLoaderPath, isDev, stats);

    // 1. Enable babel-loader's own safe per-file disk cache (never breaks Taro base.wxml)
    if (typeof rule.loader === 'string' && rule.loader.includes('babel-loader')) {
      rule.options = Object.assign({}, rule.options || {}, {
        cacheDirectory: true,
        cacheCompression: false
      });
      if ((isDev || process.platform === 'linux') && threadLoaderPath) {
        const babelEntry = { loader: rule.loader, options: rule.options };
        delete rule.loader;
        delete rule.options;
        rule.use = [makeThreadUse(threadLoaderPath, isDev), babelEntry];
        stats.threaded++;
      }
      patched++;
    }
    if (Array.isArray(rule.use)) {
      let hasBabel = false;
      let babelIdx = -1;
      let hasThread = false;
      let hasEsbuild = false;
      for (let i = 0; i < rule.use.length; i++) {
        const u = rule.use[i];
        const loaderName = typeof u === 'string' ? u : (u && u.loader);
        if (loaderName && String(loaderName).includes('esbuild-loader')) {
          hasEsbuild = true;
        }
        if (loaderName && String(loaderName).includes('thread-loader')) {
          hasThread = true;
        }
        if (loaderName && String(loaderName).includes('babel-loader')) {
          rule.use[i] = enableBabelCache(u);
          hasBabel = true;
          if (babelIdx === -1) babelIdx = i;
          patched++;
        }
        // Fast-skip @linaria/webpack5-loader for files that don't mention 'linaria' (safe in both dev & prod builds)
        if (loaderName && String(loaderName).includes('linaria')) {
          const fastLinariaPath = path.join(os.homedir(), '.weapp-shadow', 'linaria-fast-loader.cjs');
          try {
            global.__weappShadowRealLinariaLoader = require.resolve(String(loaderName), { paths: [process.cwd()] });
          } catch (_) {
            global.__weappShadowRealLinariaLoader = String(loaderName);
          }
          if (typeof u === 'string') {
            rule.use[i] = { loader: fastLinariaPath, options: { sourceMap: false } };
          } else if (u && typeof u === 'object') {
            u.loader = fastLinariaPath;
            if (isDev) {
              u.options = Object.assign({}, u.options || {}, { sourceMap: false });
            }
          }
          stats.linariaFast++;
        }
        // Disable CSS/PostCSS sourceMaps in dev mode (keep sass/less sourceMap if resolve-url-loader is present)
        if (isDev && loaderName && /(?:css-loader|postcss-loader)/.test(String(loaderName))) {
          if (u && typeof u === 'object' && u.options && typeof u.options === 'object') {
            u.options.sourceMap = false;
          }
        }
        // 3. In dev mode, strip autoprefixer from postcss-loader (WeChat MiniProgram uses fixed WebView/Chromium)
        if (isDev && loaderName && String(loaderName).includes('postcss-loader')) {
          stats.postcssStripped += stripAutoprefixerFromPostcss(u);
        }
      }
      // Keep esbuild-loader + babel-loader intact (babel.config.js may contain required plugins like babel-plugin-import/decorators)
      // Attach thread-loader right before babel-loader ONLY if no linaria loader comes after it
      if ((isDev || process.platform === 'linux') && hasBabel && !hasThread && threadLoaderPath && babelIdx >= 0) {
        let hasLinariaAfter = false;
        for (let j = babelIdx + 1; j < rule.use.length; j++) {
          const u = rule.use[j];
          const loaderName = typeof u === 'string' ? u : (u && u.loader);
          if (loaderName && String(loaderName).includes('linaria')) {
            hasLinariaAfter = true;
            break;
          }
        }
        if (!hasLinariaAfter) {
          rule.use.splice(babelIdx, 0, makeThreadUse(threadLoaderPath, isDev));
          stats.threaded++;
        }
      }
      // 2. For third-party node_modules (excluding UI libraries, @taroify, mobx, react, or WEAPP_SHADOW_SWC_EXCLUDE), offload JS/TS to Rust swc-loader
      if (hasBabel && swcLoaderPath && rule.test && String(rule.test).includes('sx')) {
        const extraExcludes = (process.env.WEAPP_SHADOW_SWC_EXCLUDE || '')
          .split(',')
          .map((s) => s.trim())
          .filter(Boolean);
        extraRules.push({
          test: /\.[tj]sx?$/i,
          include: (fp) =>
            /[\\/]node_modules[\\/]/.test(fp) &&
            !/-ui[\\/]/.test(fp) &&
            !fp.includes('@taroify') &&
            !fp.includes('mobx') &&
            !fp.includes('/react/') &&
            !fp.includes('\\react\\') &&
            !extraExcludes.some((ex) => fp.includes(ex)),
          use: [makeSwcUse(swcLoaderPath)]
        });
      }
    } else if (rule.use && typeof rule.use === 'object') {
      if (typeof rule.use.loader === 'string' && rule.use.loader.includes('babel-loader')) {
        const babelEntry = enableBabelCache(rule.use);
        if ((isDev || process.platform === 'linux') && threadLoaderPath) {
          rule.use = [makeThreadUse(threadLoaderPath, isDev), babelEntry];
          stats.threaded++;
        } else {
          rule.use = babelEntry;
        }
        patched++;
      } else if (isDev && typeof rule.use.loader === 'string' && rule.use.loader.includes('postcss-loader')) {
        stats.postcssStripped += stripAutoprefixerFromPostcss(rule.use);
      }
    }
  }

  for (const er of extraRules) {
    rules.unshift(er);
  }
  return patched;
}

function patchWebpackConfig(cfg, webpackLib) {
  if (!cfg || typeof cfg !== 'object') return;
  if (Array.isArray(cfg)) {
    cfg.forEach((c) => patchWebpackConfig(c, webpackLib));
    return;
  }

  const isDev = cfg.mode === 'development' || process.env.NODE_ENV === 'development';
  const tempOut = process.env.WEAPP_SHADOW_TEMP_OUT;
  if (tempOut) {
    cfg.output = Object.assign({}, cfg.output || {}, { path: tempOut });
    cfg.watchOptions = Object.assign({}, cfg.watchOptions || {}, {
      ignored: /(?:dist-shadow|\.weapp-shadow-temp|[\\/]dist[\\/]|[\\/]node_modules[\\/])/
    });
  }
  const fastEnabled = process.env.WEAPP_SHADOW_FAST !== '0';
  let usedScopedSourceMap = false;
  if (fastEnabled) {
    if (isDev && process.env.WEAPP_SHADOW_SOURCEMAP === '1' && webpackLib && webpackLib.SourceMapDevToolPlugin && Array.isArray(cfg.plugins)) {
      cfg.devtool = false;
      cfg.plugins.push(
        new webpackLib.SourceMapDevToolPlugin({
          filename: '[file].map',
          columns: false,
          module: false,
          exclude: [/(?:^|\/)(?:vendors|taro|runtime|common)\.js$/, /\.wxss$/, /\.css$/]
        })
      );
      usedScopedSourceMap = true;
    } else if (isDev) {
      // .map files are ignored by watcher and not synced to dist/, so skip generating them by default to save RAM & seal/emit time
      cfg.devtool = false;
    } else if (cfg.devtool === 'source-map' || cfg.devtool === 'cheap-module-source-map') {
      // 生产构建默认不生成 sourcemap；只有构建方显式配置了 source-map 时才降级为 cheap-source-map
      cfg.devtool = 'cheap-source-map';
    }
    // Skip slow dev-only sealing/emit passes (SizeLimitsPlugin, FlagDependencyUsagePlugin)
    cfg.performance = false;
    // Memoize custom splitChunks cacheGroup.test functions per (chunkGraph, module) to speed up sealing
    if (cfg.optimization && cfg.optimization.splitChunks && cfg.optimization.splitChunks.cacheGroups) {
      const cgs = cfg.optimization.splitChunks.cacheGroups;
      for (const key of Object.keys(cgs)) {
        const cg = cgs[key];
        if (cg && typeof cg.test === 'function' && !cg.test.__weappShadowMemo) {
          const origTest = cg.test;
          const graphCache = new WeakMap();
          const wrappedTest = function (mod, ctx) {
            const cgObj = ctx && ctx.chunkGraph;
            if (!cgObj || !mod || typeof mod !== 'object') {
              return origTest.call(this, mod, ctx);
            }
            let modMap = graphCache.get(cgObj);
            if (!modMap) {
              modMap = new WeakMap();
              graphCache.set(cgObj, modMap);
            }
            if (modMap.has(mod)) {
              return modMap.get(mod);
            }
            const res = origTest.call(this, mod, ctx);
            modMap.set(mod, res);
            return res;
          };
          wrappedTest.__weappShadowMemo = true;
          cg.test = wrappedTest;
        }
      }
    }
  }
  // Enable Webpack 5 filesystem cache by default in both dev and `ws -f build` (opt-out via WEAPP_SHADOW_NO_CACHE=1).
  // In prod/CI builds, store cache under node_modules/.cache/weapp-shadow so Jenkins/Docker mounted workspaces persist it automatically!
  if (fastEnabled) {
    const fs = require('fs');
    const crypto = require('crypto');
    const projHash = process.env.WEAPP_SHADOW_PROJ_HASH || crypto.createHash('md5').update(process.cwd()).digest('hex').slice(0, 8);
    if (process.env.WEAPP_SHADOW_NO_CACHE === '1') {
      cfg.cache = { type: 'memory', maxGenerations: 1 };
    } else {
      const cacheRoot = isDev
        ? path.join(os.homedir(), '.weapp-shadow')
        : path.join(process.cwd(), 'node_modules', '.cache', 'weapp-shadow');
      const cacheDir = path.join(cacheRoot, 'webpack-cache', projHash);
      const buildDeps = [];
      for (const rel of ['package.json', 'config/index.js', 'config/dev.js', 'config/prod.js', 'src/app.config.js', 'src/app.config.ts']) {
        const p = path.join(process.cwd(), rel);
        if (fs.existsSync(p)) buildDeps.push(p);
      }
      cfg.cache = {
        type: 'filesystem',
        cacheDirectory: cacheDir,
        version: 'ws-v7-' + (isDev ? 'dev' : 'prod') + '-' + (process.env.WEAPP_SHADOW_LAZY === '1' ? 'lazy' : 'full'),
        compression: false,
        maxMemoryGenerations: 1,
        buildDependencies: buildDeps.length > 0 ? { config: buildDeps } : undefined
      };
      // Guard against Taro 3.x filesystem-cache bug that emits broken `="{{i.}}"` in base.wxml on 2nd run
      if (Array.isArray(cfg.plugins)) {
        const backupDir = path.join(cacheRoot, 'base-wxml');
        const backupFile = path.join(backupDir, projHash + '.wxml');
        cfg.plugins.push({
          apply(compiler) {
            compiler.hooks.afterEmit.tap('WeappShadowBaseWxmlGuard', (compilation) => {
              try {
                const outPath = (compiler.options && compiler.options.output && compiler.options.output.path) || path.join(process.cwd(), 'dist');
                const baseWxml = path.join(outPath, 'base.wxml');
                if (!fs.existsSync(baseWxml)) return;
                const content = fs.readFileSync(baseWxml, 'utf8');
                if (content.includes('="{{i.}}"')) {
                  if (fs.existsSync(backupFile)) {
                    fs.copyFileSync(backupFile, baseWxml);
                    console.log('[weapp-shadow cache] 已自动修复 Taro base.wxml 缓存残缺');
                  }
                } else if (content.length > 200) {
                  fs.mkdirSync(backupDir, { recursive: true });
                  fs.writeFileSync(backupFile, content, 'utf8');
                }
              } catch (_) {}
            });
          }
        });
      }
    }
    cfg.snapshot = Object.assign({}, cfg.snapshot || {}, {
      managedPaths: [/^(.+?[\\/]node_modules[\\/])/]
    });
    cfg.watchOptions = Object.assign({}, cfg.watchOptions || {}, {
      ignored: /(?:dist-shadow|\.weapp-shadow-temp|[\\/]dist[\\/]|[\\/]node_modules[\\/])/
    });
    // 这些优化只适用于开发态；生产构建必须保留 Taro 的压缩与 Tree Shaking 配置
    if (isDev) {
      cfg.optimization = Object.assign({}, cfg.optimization || {}, {
        minimize: false,
        usedExports: false,
        sideEffects: false,
        removeAvailableModules: false,
        removeEmptyChunks: false
      });
    }
  }
  const swcLoaderPath = fastEnabled ? resolveSwcLoader() : null;
  const threadLoaderPath = fastEnabled ? resolveThreadLoader() : null;
  if (fastEnabled && cfg.module && Array.isArray(cfg.module.rules)) {
    const stats = { threaded: 0, postcssStripped: 0, linariaFast: 0, dedupedBabel: 0 };
    const count = replaceBabelWithSwc(cfg.module.rules, swcLoaderPath, threadLoaderPath, isDev, stats);
    if ((count > 0 || stats.postcssStripped > 0 || stats.linariaFast > 0) && !process.__weappShadowLogged) {
      process.__weappShadowLogged = true;
      const parts = [];
      if (swcLoaderPath && count > 0) parts.push('SWC 加速 ' + count + ' 处');
      if (stats.linariaFast > 0) parts.push('Linaria 快速跳过 ' + stats.linariaFast + ' 处');
      if (stats.dedupedBabel > 0) parts.push('去重 Babel ' + stats.dedupedBabel + ' 处');
      if (stats.threaded > 0) parts.push('thread-loader ' + stats.threaded + ' 处');
      if (stats.postcssStripped > 0) parts.push('跳过 autoprefixer ' + stats.postcssStripped + ' 处');
      if (usedScopedSourceMap) parts.push('仅业务SourceMap');
      else if (isDev && cfg.devtool === false) parts.push('devtool:false');
      if (isDev && cfg.cache && cfg.cache.type === 'filesystem') parts.push('磁盘缓存');
      if (parts.length > 0) {
        console.log('[weapp-shadow turbo] ' + parts.join(' | '));
      }
    }
  }
  // Lightweight phase timing plugin
  if (Array.isArray(cfg.plugins)) {
    cfg.plugins.push({
      apply(compiler) {
        let tCompile = 0, tFinish = 0, tEmit = 0;
        compiler.hooks.compile.tap('WeappShadowTiming', () => { tCompile = Date.now(); tFinish = 0; tEmit = 0; });
        compiler.hooks.compilation.tap('WeappShadowTiming', (compilation) => {
          compilation.hooks.finishModules.tap('WeappShadowTiming', () => { tFinish = Date.now(); });
        });
        compiler.hooks.emit.tap('WeappShadowTiming', () => { tEmit = Date.now(); });
        compiler.hooks.done.tap('WeappShadowTiming', () => {
          const now = Date.now();
          if (tCompile > 0) {
            const buildS = tFinish > tCompile ? ((tFinish - tCompile) / 1000).toFixed(2) : '?';
            const sealS = tEmit > tFinish && tFinish > 0 ? ((tEmit - tFinish) / 1000).toFixed(2) : '?';
            const emitS = tEmit > 0 ? ((now - tEmit) / 1000).toFixed(2) : '?';
            const totalS = ((now - tCompile) / 1000).toFixed(2);
            console.log(`[weapp-shadow timing] build=${buildS}s | seal=${sealS}s | emit=${emitS}s | total=${totalS}s`);
          }
        });
      }
    });
  }

  // On-demand lazy subpackage compilation (--lazy) via native Webpack loader + addDependency
  if (process.env.WEAPP_SHADOW_LAZY === '1') {
    const fs = require('fs');
    const loaderPath = path.join(os.homedir(), '.weapp-shadow', 'lazy-loader.cjs');
    if (fs.existsSync(loaderPath) && cfg.module && Array.isArray(cfg.module.rules)) {
      cfg.module.rules.push({
        test: /\.[tj]sx?$/i,
        enforce: 'pre',
        use: [loaderPath]
      });
      console.log('[weapp-shadow lazy] 已挂载按需分包懒编译 Loader（主包与异步分包正常编译）');
    }
  }
}

Module._load = function (request, parent, isMain) {
  const exported = origLoad.apply(this, arguments);
  if (request === 'webpack' && typeof exported === 'function') {
    if (exported.__weappShadowProxy) {
      return exported.__weappShadowProxy;
    }
    const proxy = new Proxy(exported, {
      apply(target, thisArg, argArray) {
        try {
          if (argArray && argArray[0]) {
            patchWebpackConfig(argArray[0], exported);
          }
        } catch (_) {}
        return Reflect.apply(target, thisArg, argArray);
      }
    });
    try {
      Object.defineProperty(exported, '__weappShadowProxy', { value: proxy });
    } catch (_) {}
    return proxy;
  }
  return exported;
};
"#;
    std::fs::write(&hook_path, script.trim_start())?;
    Ok(hook_path)
}

fn wechat_devtools_data_dir() -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").context("HOME environment variable not set")?;
        return Ok(PathBuf::from(home).join("Library/Application Support/微信开发者工具"));
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let p = PathBuf::from(&local).join("微信开发者工具").join("User Data");
            if p.exists() {
                return Ok(p);
            }
            return Ok(PathBuf::from(local).join("微信开发者工具"));
        }
        let appdata = std::env::var("APPDATA").context("LOCALAPPDATA/APPDATA not set")?;
        return Ok(PathBuf::from(appdata).join("微信开发者工具"));
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let home = std::env::var("HOME").context("HOME environment variable not set")?;
        Ok(PathBuf::from(home).join(".config/wechat_devtools"))
    }
}

fn clean_wechat_devtools_cache() -> Result<u64> {
    let base = wechat_devtools_data_dir()?;
    if !base.exists() {
        return Ok(0);
    }

    let mut targets: Vec<PathBuf> = vec![base.join("Cache"), base.join("Crashpad/completed")];

    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.join("WeappCache").exists() {
                    targets.push(p.join("WeappCache"));
                }
                if p.join("WeappLog").exists() {
                    targets.push(p.join("WeappLog"));
                }
            }
        }
    }

    let partitions = base.join("Partitions");
    if let Ok(entries) = std::fs::read_dir(&partitions) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                for sub in ["Cache", "Code Cache", "GPUCache"] {
                    let t = p.join(sub);
                    if t.exists() {
                        targets.push(t);
                    }
                }
            }
        }
    }

    let mut freed_bytes: u64 = 0;
    for dir in targets {
        if let Ok(children) = std::fs::read_dir(&dir) {
            for child in children.flatten() {
                let cp = child.path();
                freed_bytes += dir_size(&cp);
                if cp.is_dir() {
                    let _ = std::fs::remove_dir_all(&cp);
                } else {
                    let _ = std::fs::remove_file(&cp);
                }
            }
        }
    }
    Ok(freed_bytes)
}

fn dir_size(path: &Path) -> u64 {
    if path.is_file() {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            total += dir_size(&entry.path());
        }
    }
    total
}

fn open_in_wechat_devtools(shadow_root: &Path) {
    #[cfg(target_os = "macos")]
    {
        let cli = "/Applications/wechatwebdevtools.app/Contents/MacOS/cli";
        if Path::new(cli).exists() {
            // If WeChat DevTools is already running, quit it cleanly first
            let is_running = Command::new("pgrep")
                .args(["-f", "wechatwebdevtools.app"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if is_running {
                let _ = Command::new("osascript")
                    .args(["-e", r#"quit app "wechatwebdevtools""#])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                // Wait until WeChat DevTools fully exits (up to 4s) before reopening
                for _ in 0..20 {
                    std::thread::sleep(Duration::from_millis(200));
                    let still_running = Command::new("pgrep")
                        .args(["-f", "wechatwebdevtools.app"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .map(|s| s.success())
                        .unwrap_or(false);
                    if !still_running {
                        break;
                    }
                }
                std::thread::sleep(Duration::from_millis(300));
            }
            let _ = Command::new(cli)
                .arg("open")
                .arg("--project")
                .arg(shadow_root)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Program Files (x86)\Tencent\微信web开发者工具\cli.bat",
            r"C:\Program Files\Tencent\微信web开发者工具\cli.bat",
        ];
        if let Some(cli) = candidates.iter().find(|p| Path::new(p).exists()) {
            let _ = Command::new("taskkill")
                .args(["/IM", "wechatdevtools.exe", "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            std::thread::sleep(Duration::from_millis(800));
            let _ = Command::new("cmd")
                .arg("/C")
                .arg(cli)
                .arg("open")
                .arg("--project")
                .arg(shadow_root)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
    }
}

fn now_hms() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let local = (secs + 8 * 3600) % 86400;
    let h = local / 3600;
    let m = (local % 3600) / 60;
    let s = local % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                while let Some(&nc) = chars.peek() {
                    chars.next();
                    if ('@'..='~').contains(&nc) {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' || c.is_control() && c != '\t' {
            continue;
        }
        out.push(c);
    }
    // Restore real visual progress for WebpackBar lines (which use colored full-block █ chars)
    if out.contains("Webpack") && out.contains("█") {
        if let Some(pct_start) = out.find('(') {
            if let Some(pct_end) = out[pct_start..].find("%)") {
                if let Ok(pct) = out[pct_start + 1..pct_start + pct_end].trim().parse::<usize>() {
                    let bar_len = 20usize;
                    let filled = ((pct * bar_len) / 100).min(bar_len);
                    let real_bar = format!("{}{}", "█".repeat(filled), "░".repeat(bar_len - filled));
                    if let (Some(first_blk), Some(last_blk)) = (out.find('█'), out.rfind('█')) {
                        let end_idx = last_blk + '█'.len_utf8();
                        out.replace_range(first_blk..end_idx, &real_bar);
                    }
                }
            }
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn parse_tasklist_mem_kb(csv_line: &str) -> f64 {
    // CSV format: "image","pid","session","session#","12,345 K"
    if let Some(last_col) = csv_line.rsplit(',').next() {
        let digits: String = last_col.chars().filter(|c| c.is_ascii_digit()).collect();
        return digits.parse::<f64>().unwrap_or(0.0);
    }
    0.0
}

fn self_resource_usage() -> String {
    #[cfg(not(target_os = "windows"))]
    {
        let pid = std::process::id().to_string();
        if let Ok(out) = Command::new("ps")
            .args(["-o", "%cpu=,rss=", "-p", &pid])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let parts: Vec<&str> = txt.split_whitespace().collect();
            if parts.len() >= 2 {
                let cpu = parts[0];
                let rss_kb: f64 = parts[1].parse().unwrap_or(0.0);
                return format!("CPU {}% · 内存 {:.1} MB", cpu, rss_kb / 1024.0);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        let filter = format!("PID eq {}", std::process::id());
        if let Ok(out) = Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            if let Some(line) = txt.lines().find(|l| l.starts_with('"')) {
                let kb = parse_tasklist_mem_kb(line);
                if kb > 0.0 {
                    return format!("内存 {:.1} MB", kb / 1024.0);
                }
            }
        }
    }
    "轻量运行中".to_string()
}

fn wechat_ide_resource_usage() -> String {
    #[cfg(not(target_os = "windows"))]
    {
        if let Ok(out) = Command::new("ps")
            .args(["-eo", "%cpu=,rss=,comm="])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut total_cpu = 0.0f64;
            let mut total_rss_kb = 0.0f64;
            let mut count = 0usize;
            for line in txt.lines() {
                if line.contains("wechatwebdevtools") {
                    let parts: Vec<&str> = line.split_whitespace().collect();
                    if parts.len() >= 2 {
                        total_cpu += parts[0].parse::<f64>().unwrap_or(0.0);
                        total_rss_kb += parts[1].parse::<f64>().unwrap_or(0.0);
                        count += 1;
                    }
                }
            }
            if count == 0 {
                return "未运行".to_string();
            }
            let mb = total_rss_kb / 1024.0;
            if mb >= 1024.0 {
                return format!("CPU {:.1}% · {:.2} GB ({}进程)", total_cpu, mb / 1024.0, count);
            }
            return format!("CPU {:.1}% · {:.0} MB ({}进程)", total_cpu, mb, count);
        }
    }
    #[cfg(target_os = "windows")]
    {
        if let Ok(out) = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq wechatdevtools.exe", "/FO", "CSV", "/NH"])
            .output()
        {
            let txt = String::from_utf8_lossy(&out.stdout);
            let mut total_kb = 0.0f64;
            let mut count = 0usize;
            for line in txt.lines() {
                if line.starts_with('"') && line.to_lowercase().contains("wechatdevtools") {
                    total_kb += parse_tasklist_mem_kb(line);
                    count += 1;
                }
            }
            if count == 0 {
                return "未运行".to_string();
            }
            let mb = total_kb / 1024.0;
            if mb >= 1024.0 {
                return format!("{:.2} GB ({}进程)", mb / 1024.0, count);
            }
            return format!("{:.0} MB ({}进程)", mb, count);
        }
    }
    "监控中".to_string()
}

fn render_tui(frame: &mut ratatui::Frame, state: &mut DashboardState, usage: &str, ide_usage: &str) {
    let green = Style::default().fg(Color::Green);
    let bright = Style::default().fg(Color::LightGreen).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::DarkGray);

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(11), // Top monitor card
            Constraint::Min(6),     // Bottom scrollable build logs
            Constraint::Length(1),  // Footer help bar
        ])
        .split(frame.area());

    // Split top card into info + gauge
    let top_block = Block::default()
        .title(Span::styled(
            format!(" ⚡ WeApp Shadow 实时监控 · {} ", now_hms()),
            bright,
        ))
        .borders(Borders::ALL)
        .border_style(green);
    let inner_top = top_block.inner(chunks[0]);
    frame.render_widget(top_block, chunks[0]);

    let top_rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(1),
        ])
        .split(inner_top);

    let mut info_spans = vec![
        Span::styled(" 镜像: ", green),
        Span::styled(format!("./{}", state.shadow_name), bright),
        Span::styled(format!(" ({}文件)  ", state.init_files), dim),
        Span::styled("占用: ", green),
        Span::styled(usage.to_string(), bright),
    ];
    if !state.lazy_info.is_empty() {
        info_spans.push(Span::styled("  |  ", dim));
        info_spans.push(Span::styled("缓存页: ", green));
        info_spans.push(Span::styled(state.lazy_info.clone(), bright));
    }
    let info_line = Line::from(info_spans);
    frame.render_widget(Paragraph::new(info_line), top_rows[0]);

    let blocked = state.total_raw_events.saturating_sub(state.total_synced);
    let pct = if state.total_raw_events > 0 {
        (blocked as f64 / state.total_raw_events as f64) * 100.0
    } else {
        100.0
    };
    let gauge = Gauge::default()
        .gauge_style(Style::default().fg(Color::Green).bg(Color::Black))
        .percent(pct.round().clamp(0.0, 100.0) as u16)
        .label(format!(
            "降噪率 {:.1}% (拦截 {} / 同步 {} · 最近 {}ms)",
            pct, blocked, state.total_synced, state.last_sync_ms
        ));
    frame.render_widget(gauge, top_rows[1]);

    let compile_text = match (state.first_compile_secs, state.build_start) {
        (Some(secs), _) => format!("首次编译: {:.1}s", secs),
        (None, Some(st)) => format!("编译中: {:.1}s", st.elapsed().as_secs_f64()),
        _ => "监听模式".to_string(),
    };
    let hot_text = if !state.last_hot_compile.is_empty() {
        format!("热更: {}", state.last_hot_compile)
    } else if !state.last_sync_time.is_empty() {
        format!("同步: {}ms", state.last_sync_ms)
    } else {
        "热更: 暂无".to_string()
    };

    let ide_line = Line::from(vec![
        Span::styled(" 微信IDE: ", green),
        Span::styled(ide_usage.to_string(), bright),
        Span::styled(" | ", dim),
        Span::styled(state.turbo_status.clone(), bright),
        Span::styled(" | ", dim),
        Span::styled(compile_text, bright),
        Span::styled(" | ", dim),
        Span::styled(hot_text, bright),
    ]);
    frame.render_widget(Paragraph::new(ide_line), top_rows[2]);

    let mut changed_lines: Vec<Line> = Vec::new();
    if state.last_changed.is_empty() && state.last_removed.is_empty() {
        changed_lines.push(Line::from(Span::styled(" 等待文件变动...", dim)));
    } else {
        for f in state.last_changed.iter().take(4) {
            changed_lines.push(Line::from(Span::styled(format!(" ✎ {}", f), bright)));
        }
        for f in state.last_removed.iter().take(2) {
            changed_lines.push(Line::from(Span::styled(format!(" ✕ {}", f), green)));
        }
        let total = state.last_changed.len() + state.last_removed.len();
        if total > changed_lines.len() {
            changed_lines.push(Line::from(Span::styled(
                format!(" ... 其余 {} 个文件", total - changed_lines.len()),
                dim,
            )));
        }
    }
    frame.render_widget(Paragraph::new(changed_lines), top_rows[3]);

    // Bottom scrollable build logs
    let log_height = chunks[1].height.saturating_sub(2) as usize;
    let inner_width = chunks[1].width.saturating_sub(3).max(1) as usize;
    let total_lines = state.build_lines.len();
    let visual_lines: usize = state
        .build_lines
        .iter()
        .map(|l| {
            let w = l.chars().count();
            ((w.max(1) + inner_width - 1) / inner_width).max(1)
        })
        .sum();
    let max_scroll = visual_lines.saturating_sub(log_height);
    if state.auto_follow {
        state.scroll_offset = max_scroll;
    } else if state.scroll_offset > max_scroll {
        state.scroll_offset = max_scroll;
    }

    let log_title = format!(
        " 构建输出 ({} 行 · {}) ",
        total_lines,
        if state.auto_follow { "自动跟随" } else { "手动滚动中" }
    );
    let log_items: Vec<Line> = if state.build_lines.is_empty() {
        vec![Line::from(Span::styled(" 等待构建输出...", dim))]
    } else {
        state
            .build_lines
            .iter()
            .map(|l| Line::from(Span::styled(l.as_str(), green)))
            .collect()
    };

    let log_para = Paragraph::new(log_items)
        .block(
            Block::default()
                .title(Span::styled(log_title, bright))
                .borders(Borders::ALL)
                .border_style(green),
        )
        .wrap(Wrap { trim: false })
        .scroll((state.scroll_offset as u16, 0));
    frame.render_widget(log_para, chunks[1]);

    let mut sb_state = ScrollbarState::new(max_scroll.max(1)).position(state.scroll_offset);
    let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .style(green)
        .begin_symbol(Some("▲"))
        .end_symbol(Some("▼"));
    frame.render_stateful_widget(scrollbar, chunks[1], &mut sb_state);

    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" [滚轮/↑↓]", bright),
        Span::styled(" 滚动  ", dim),
        Span::styled("[b]", bright),
        Span::styled(" 到底部  ", dim),
        Span::styled("[f]", bright),
        Span::styled(
            if state.auto_follow { " 自动滚动:开  " } else { " 自动滚动:关  " },
            if state.auto_follow { bright } else { dim },
        ),
        Span::styled("[t]", bright),
        Span::styled(" 到顶部  ", dim),
        Span::styled("[c]", bright),
        Span::styled(" 清屏  ", dim),
        Span::styled("[o]", bright),
        Span::styled(" 打开IDE  ", dim),
        Span::styled("[q/Ctrl+C]", bright),
        Span::styled(" 退出", dim),
    ]));
    frame.render_widget(footer, chunks[2]);
}

fn run_doctor() {
    println!("\n  \x1b[92m⚡ WeApp Shadow 环境体检 (ws doctor)\x1b[0m\n");
    let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    println!("  [系统] OS={} ({}) · CPU={} 线程", std::env::consts::OS, std::env::consts::ARCH, threads);

    // 1. Node.js version & memory
    let node_ver = Command::new("node")
        .arg("-v")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    match node_ver {
        Some(v) => println!("  \x1b[92m✓\x1b[0m Node.js: {}", v),
        None => println!("  \x1b[91m✕\x1b[0m Node.js: 未检测到 node 命令"),
    }
    let node_opts = std::env::var("NODE_OPTIONS").unwrap_or_default();
    if node_opts.contains("max-old-space-size") {
        println!("  \x1b[92m✓\x1b[0m NODE_OPTIONS: {}", node_opts);
    } else {
        println!("  \x1b[93m!\x1b[0m NODE_OPTIONS 未设置 --max-old-space-size（大项目建议设为 4096 或 8192）");
    }

    // 2. swc-loader check
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    let ws_home = PathBuf::from(&home).join(".weapp-shadow");
    let cwd = std::env::current_dir().unwrap_or_default();
    let has_swc = cwd.join("node_modules/swc-loader").exists()
        || ws_home.join("swc/node_modules/swc-loader").exists();
    if has_swc {
        println!("  \x1b[92m✓\x1b[0m Rust SWC (swc-loader): 已就绪");
    } else {
        println!("  \x1b[93m!\x1b[0m Rust SWC (swc-loader): 未安装（建议执行以下命令安装到全局加速 node_modules 转译）");
        println!("      mkdir -p \"{}\" && npm --prefix \"{}\" install swc-loader @swc/core", ws_home.join("swc").display(), ws_home.join("swc").display());
    }

    // 3. WeChat DevTools CLI check
    #[cfg(target_os = "macos")]
    {
        let cli = "/Applications/wechatwebdevtools.app/Contents/MacOS/cli";
        if Path::new(cli).exists() {
            println!("  \x1b[92m✓\x1b[0m 微信开发者工具 CLI: 已找到");
        } else {
            println!("  \x1b[93m!\x1b[0m 微信开发者工具 CLI: 未在 /Applications 找到");
        }
    }
    #[cfg(target_os = "windows")]
    {
        let candidates = [
            r"C:\Program Files (x86)\Tencent\微信web开发者工具\cli.bat",
            r"C:\Program Files\Tencent\微信web开发者工具\cli.bat",
        ];
        if let Some(cli) = candidates.iter().find(|p| Path::new(p).exists()) {
            println!("  \x1b[92m✓\x1b[0m 微信开发者工具 CLI: {}", cli);
        } else {
            println!("  \x1b[93m!\x1b[0m 微信开发者工具 CLI: 未在默认安装路径找到");
        }
        // Windows Defender exclusion check & one-liner
        println!("  \x1b[93m!\x1b[0m Windows 提速必做：将项目目录与 .weapp-shadow 加入 Windows Defender 排除项（管理员 PowerShell）：");
        println!(
            "      Add-MpPreference -ExclusionPath \"{}\", \"{}\"",
            cwd.display(),
            ws_home.display()
        );
    }

    // 4. Project cache & lazy status
    let proj_key = cwd.to_string_lossy().to_string();
    let proj_hash = blake3::hash(proj_key.as_bytes()).to_hex().to_string();
    let lazy_cfg = ws_home.join(format!("lazy-{}.json", &proj_hash[..8]));
    if let Ok(txt) = std::fs::read_to_string(&lazy_cfg) {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&txt) {
            let roots = json.get("active").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            let pages = json.get("activePages").and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
            println!("  \x1b[92m✓\x1b[0m 当前项目懒编译记忆: {} 个常驻分包 + {} 个已激活单页（ws -r 可清空）", roots, pages);
        }
    } else {
        println!("  \x1b[92m✓\x1b[0m 当前项目懒编译记忆: 干净状态");
    }
    println!();
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = Args::parse();

    // Enable all optimizations by default (-f -l -c -o) when no explicit mode flags are passed,
    // regardless of whether invoked as `ws` or `weapp-shadow`.
    let is_doctor = args.rest.first().map(|s| s.as_str()) == Some("doctor");
    // `ws build` 子命令；若当前目录恰好存在名为 build 的目录且只传了这一个参数，则按项目路径处理（同名目录请用 ./build）
    let is_build = args.rest.first().map(|s| s.as_str()) == Some("build")
        && !args.print_path_only
        && (args.rest.len() > 1 || !Path::new(&args.rest[0]).is_dir());
    if is_build {
        // 全量打包模式：关闭懒编译与 IDE 相关行为，保持与 CI 一致的纯构建输出
        args.lazy = false;
        args.open = false;
        args.clean_ide_cache = false;
    } else {
        let has_explicit_mode_flags = args.fast || args.lazy || args.clean_ide_cache || args.open;
        if !has_explicit_mode_flags && !args.rest.is_empty() && !args.print_path_only && !is_doctor {
            if !args.no_fast { args.fast = true; }
            if !args.no_lazy { args.lazy = true; }
            if !args.no_clean { args.clean_ide_cache = true; }
            if !args.no_open { args.open = true; }
        }
    }

    if args.verbose {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
            .init();
    }

    if args.reset {
        let target_dir = if args.rest.len() == 1 && Path::new(&args.rest[0]).is_dir() {
            std::fs::canonicalize(&args.rest[0]).unwrap_or_else(|_| PathBuf::from(&args.rest[0]))
        } else {
            std::env::current_dir()
                .ok()
                .and_then(|p| std::fs::canonicalize(p).ok())
                .unwrap_or_default()
        };
        let ph = project_hash(&target_dir);
        if let Ok(home) = std::env::var("HOME").or_else(|_| std::env::var("USERPROFILE")) {
            let base = PathBuf::from(home).join(".weapp-shadow");
            let _ = std::fs::remove_file(base.join(format!("lazy-{}.json", ph)));
            let _ = std::fs::remove_dir_all(base.join("webpack-cache").join(&ph));
            let _ = std::fs::remove_dir_all(base.join("temp").join(&ph));
            let _ = std::fs::remove_file(base.join("base-wxml").join(format!("{}.wxml", ph)));
        }
        println!("  \x1b[92m✓\x1b[0m \x1b[32m已清空当前项目缓存与懒编译记忆 (hash={}, 不影响其他项目)\x1b[0m", ph);
        if args.rest.is_empty() && !args.clean_ide_cache {
            return Ok(());
        }
    }

    if args.clean_ide_cache {
        let freed = clean_wechat_devtools_cache()?;
        println!(
            "  \x1b[92m✓\x1b[0m \x1b[32m已清理微信开发者工具缓存与日志 (释放 {:.1} MB)\x1b[0m",
            freed as f64 / (1024.0 * 1024.0)
        );
        if args.rest.is_empty() {
            return Ok(());
        }
    }

    if args.rest.first().map(|s| s.as_str()) == Some("doctor") {
        run_doctor();
        return Ok(());
    }

    if args.rest.is_empty() {
        bail!("请传入项目路径或要执行的构建命令（或使用 -c 清理缓存 / doctor 环境体检）");
    }

    if is_build {
        let (program, cmd_args) = resolve_build_command(&args.rest[1..])?;
        let code = run_full_build(&args, program, cmd_args).await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    let (project_path, wrapped_cmd): (PathBuf, Option<(String, Vec<String>)>) =
        if args.rest.len() == 1 && Path::new(&args.rest[0]).is_dir() {
            (PathBuf::from(&args.rest[0]), None)
        } else {
            let cwd = std::env::current_dir()?;
            let program = args.rest[0].clone();
            let cmd_args = args.rest[1..].to_vec();
            (cwd, Some((program, cmd_args)))
        };

    let project = Arc::new(MiniProgramProject::load(&project_path)?);
    let is_wrapper = wrapped_cmd.is_some();

    // In wrapper mode: compiler emits to `.weapp-shadow-temp`, watcher mirrors deduplicated output to `./dist`
    // so WeChat DevTools points to the standard project/dist with zero user config changes.
    let (watch_source_dir, output_dir, ide_open_dir) = if is_wrapper {
        let temp_dir = deterministic_temp_dir(&project.project_dir);
        (temp_dir, project.miniprogram_dir.clone(), project.project_dir.clone())
    } else {
        let shadow_dir = deterministic_shadow_dir(&project.project_dir)?;
        (project.miniprogram_dir.clone(), shadow_dir.clone(), shadow_dir)
    };

    if args.print_path_only {
        println!("{}", output_dir.display());
        return Ok(());
    }

    if !watch_source_dir.exists() {
        std::fs::create_dir_all(&watch_source_dir)?;
    }

    // 如果命令行传入了 --appid，透传给 dist/dist-shadow 覆盖，并写入被 gitignore 的 project.private.config.json（绝不改源码 project.config.json）
    apply_appid_arg(&project, args.appid.as_deref());

    let (shadow, stats) = ShadowSync::init_with_source(&project, &watch_source_dir, &output_dir, args.reset)?;
    let shadow = Arc::new(shadow);
    let shadow_name = shadow
        .shadow_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dist")
        .to_string();

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let global_swc = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(|h| PathBuf::from(h).join(".weapp-shadow/swc/node_modules/swc-loader"))
        .unwrap_or_default();
    let has_swc = project.project_dir.join("node_modules/swc-loader").exists() || global_swc.exists();
    let turbo_status = if !args.fast {
        "普通模式".to_string()
    } else if has_swc {
        format!("⚡ Turbo加速: Rust SWC ({}线程)", threads)
    } else {
        format!("⚡ Turbo加速: 轻量SourceMap ({}线程)", threads)
    };

    let dash = Arc::new(Mutex::new(DashboardState {
        shadow_name,
        init_files: stats.copied_files + stats.skipped_unchanged,
        turbo_status,
        build_start: is_wrapper.then(std::time::Instant::now),
        first_compile_secs: None,
        ide_opened: args.open && !is_wrapper,
        auto_follow: true,
        ..Default::default()
    }));

    if args.open && !is_wrapper {
        open_in_wechat_devtools(&ide_open_dir);
    }

    let mut watcher_cfg = WatcherConfig::default();
    watcher_cfg.debounce_ms = args.debounce_ms;
    let watcher = WatcherHandle::start_on_dir(
        Arc::clone(&project),
        watch_source_dir.clone(),
        Some(output_dir.clone()),
        watcher_cfg,
    )?;
    let mut rx = watcher.tx.subscribe();
    let open_after_first_build = args.open && is_wrapper;

    let dash_watch = Arc::clone(&dash);
    let shadow_watch = Arc::clone(&shadow);
    let watch_task = tokio::spawn(async move {
        while let Ok(diff) = rx.recv().await {
            let s = shadow_watch.apply_batch(&diff);
            let synced_total = s.copied_files + s.removed_files;
            if synced_total > 0 {
                let mut st = dash_watch.lock();
                st.sync_seq += 1;
                st.total_raw_events += diff.raw_events;
                st.total_synced += synced_total;
                st.last_sync_ms = s.elapsed_ms;
                st.last_sync_time = now_hms();
                st.last_changed = diff.changed_files.clone();
                st.last_removed = diff.removed_files.clone();
            }
        }
    });

    // Spawn wrapped child if in wrapper mode
    let mut child_opt = if let Some((program, cmd_args)) = wrapped_cmd {
        #[cfg(target_os = "windows")]
        let mut child_cmd = {
            let mut c = tokio::process::Command::new("cmd");
            c.arg("/C").arg(&program).args(&cmd_args);
            c
        };
        #[cfg(not(target_os = "windows"))]
        let mut child_cmd = {
            let mut c = tokio::process::Command::new(&program);
            c.args(&cmd_args);
            c
        };

        let proj_hash = project_hash(&project.project_dir);
        child_cmd.env("WEAPP_SHADOW_PROJ_HASH", &proj_hash);
        child_cmd.env("WEAPP_SHADOW_TEMP_OUT", &watch_source_dir);
        child_cmd.env("WEAPP_SHADOW_FAST", if args.fast { "1" } else { "0" });
        if args.fast || args.lazy {
            child_cmd.env("UV_THREADPOOL_SIZE", threads.to_string());
            child_cmd.env("RAYON_NUM_THREADS", threads.to_string());
            if args.lazy {
                if let Ok((_, cfg_path, active_cnt, total_cnt)) = ensure_lazy_assets(&project) {
                    {
                        let mut st = dash.lock();
                        st.lazy_info = format!("已激活 {}/{} 分包页", active_cnt, total_cnt);
                        st.build_lines.push(format!(
                            "[weapp-shadow lazy] 当前缓存页面: 已激活 {}/{} 分包页（主包 {} 页，ws -r 可清空）",
                            active_cnt,
                            total_cnt,
                            project.main_pages.len()
                        ));
                    }
                    child_cmd.env("WEAPP_SHADOW_LAZY_CFG", &cfg_path);
                    if let Some(port) = spawn_lazy_activation_server(Arc::clone(&project), cfg_path, Arc::clone(&dash)).await {
                        child_cmd.env("WEAPP_SHADOW_LAZY_PORT", port.to_string());
                    }
                }
                child_cmd.env("WEAPP_SHADOW_LAZY", "1");
            }
        }
        // Fast 模式会启用 Webpack 磁盘缓存，Node 17+ 需要 legacy OpenSSL provider 才能使用 md4
        let dev_cache_on = std::env::var("WEAPP_SHADOW_NO_CACHE").ok().as_deref() != Some("1");
        let legacy_flag = node_legacy_openssl_flag(args.fast && dev_cache_on);
        apply_node_hook_env(&mut child_cmd, legacy_flag.as_deref());

        let mut child = child_cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to launch wrapped command: {}", program))?;

        if let Some(stdout) = child.stdout.take() {
            let d = Arc::clone(&dash);
            let shadow_stdout = Arc::clone(&shadow);
            let shadow_root_clone = ide_open_dir.clone();
            let open_flag = open_after_first_build;
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = strip_ansi(&line).trim_end().to_string();
                    if clean.is_empty() {
                        continue;
                    }
                    let ready_hint = clean.contains("[weapp-shadow timing]")
                        || clean.contains("Compiled successfully");
                    if ready_hint {
                        let _ = shadow_stdout.sync_missing();
                    }
                    let should_open = {
                        let mut st = d.lock();
                        if st.build_lines.len() >= 2000 {
                            st.build_lines.drain(0..500);
                        }
                        let hot_dur = if clean.contains("[weapp-shadow timing]") {
                            clean.find("total=").map(|idx| clean[idx + 6..].trim().to_string())
                        } else if ready_hint {
                            clean.find(" in ").map(|idx| clean[idx + 4..].trim().to_string())
                        } else {
                            None
                        };
                        st.build_lines.push(clean);
                        if ready_hint {
                            if st.first_compile_secs.is_none() {
                                if let Some(bs) = st.build_start {
                                    st.first_compile_secs = Some(bs.elapsed().as_secs_f64());
                                }
                            } else if let Some(dur) = hot_dur {
                                if !dur.is_empty() {
                                    st.last_hot_compile = dur;
                                }
                            }
                        }
                        if open_flag && ready_hint && !st.ide_opened {
                            st.ide_opened = true;
                            true
                        } else {
                            false
                        }
                    };
                    if should_open {
                        let sr = shadow_root_clone.clone();
                        std::thread::spawn(move || open_in_wechat_devtools(&sr));
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let d = Arc::clone(&dash);
            let shadow_stderr = Arc::clone(&shadow);
            let shadow_root_clone = ide_open_dir.clone();
            let open_flag = open_after_first_build;
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = strip_ansi(&line).trim_end().to_string();
                    if clean.is_empty() {
                        continue;
                    }
                    let ready_hint = clean.contains("[weapp-shadow timing]")
                        || clean.contains("Compiled successfully");
                    if ready_hint {
                        let _ = shadow_stderr.sync_missing();
                    }
                    let should_open = {
                        let mut st = d.lock();
                        if st.build_lines.len() >= 2000 {
                            st.build_lines.drain(0..500);
                        }
                        let hot_dur = if clean.contains("[weapp-shadow timing]") {
                            clean.find("total=").map(|idx| clean[idx + 6..].trim().to_string())
                        } else if ready_hint {
                            clean.find(" in ").map(|idx| clean[idx + 4..].trim().to_string())
                        } else {
                            None
                        };
                        st.build_lines.push(clean);
                        if ready_hint {
                            if st.first_compile_secs.is_none() {
                                if let Some(bs) = st.build_start {
                                    st.first_compile_secs = Some(bs.elapsed().as_secs_f64());
                                }
                            } else if let Some(dur) = hot_dur {
                                if !dur.is_empty() {
                                    st.last_hot_compile = dur;
                                }
                            }
                        }
                        if open_flag && ready_hint && !st.ide_opened {
                            st.ide_opened = true;
                            true
                        } else {
                            false
                        }
                    };
                    if should_open {
                        let sr = shadow_root_clone.clone();
                        std::thread::spawn(move || open_in_wechat_devtools(&sr));
                    }
                }
            });
        }
        Some(child)
    } else {
        None
    };

    // Enter interactive ratatui Alternate Screen + Mouse Capture
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    // Poll resource usage in a background thread so Windows `tasklist` / macOS `ps` never blocks TUI or steals CPU
    let usage_cache = Arc::new(Mutex::new((
        "轻量运行中".to_string(),
        "检测中...".to_string(),
    )));
    let usage_cache_bg = Arc::clone(&usage_cache);
    std::thread::spawn(move || {
        #[cfg(target_os = "windows")]
        let poll_interval = Duration::from_secs(4);
        #[cfg(not(target_os = "windows"))]
        let poll_interval = Duration::from_secs(2);
        loop {
            let u = self_resource_usage();
            let ide_u = wechat_ide_resource_usage();
            {
                let mut guard = usage_cache_bg.lock();
                *guard = (u, ide_u);
            }
            std::thread::sleep(poll_interval);
        }
    });
    let mut child_exited_early = false;

    loop {
        let (cached_usage, cached_ide_usage) = {
            let guard = usage_cache.lock();
            (guard.0.clone(), guard.1.clone())
        };

        {
            let mut st = dash.lock();
            terminal.draw(|f| render_tui(f, &mut st, &cached_usage, &cached_ide_usage))?;
        }

        if event::poll(Duration::from_millis(80))? {
            match event::read()? {
                Event::Key(k) => {
                    if k.code == KeyCode::Char('q')
                        || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL))
                    {
                        break;
                    }
                    let mut st = dash.lock();
                    match k.code {
                        KeyCode::Up | KeyCode::Char('k') => {
                            st.auto_follow = false;
                            st.scroll_offset = st.scroll_offset.saturating_sub(1);
                        }
                        KeyCode::Down | KeyCode::Char('j') => {
                            st.scroll_offset = st.scroll_offset.saturating_add(1);
                        }
                        KeyCode::PageUp => {
                            st.auto_follow = false;
                            st.scroll_offset = st.scroll_offset.saturating_sub(10);
                        }
                        KeyCode::PageDown => {
                            st.scroll_offset = st.scroll_offset.saturating_add(10);
                        }
                        KeyCode::Char('g') | KeyCode::Char('t') | KeyCode::Home => {
                            st.auto_follow = false;
                            st.scroll_offset = 0;
                        }
                        KeyCode::Char('G') | KeyCode::Char('b') | KeyCode::End => {
                            st.auto_follow = true;
                            st.scroll_offset = usize::MAX;
                        }
                        KeyCode::Char('f') => {
                            st.auto_follow = !st.auto_follow;
                        }
                        KeyCode::Char('c') => {
                            st.build_lines.clear();
                            st.scroll_offset = 0;
                        }
                        KeyCode::Char('o') => {
                            st.ide_opened = true;
                            let sr = ide_open_dir.clone();
                            std::thread::spawn(move || open_in_wechat_devtools(&sr));
                        }
                        _ => {}
                    }
                }
                Event::Mouse(m) => {
                    let mut st = dash.lock();
                    match m.kind {
                        MouseEventKind::ScrollUp => {
                            st.auto_follow = false;
                            st.scroll_offset = st.scroll_offset.saturating_sub(3);
                        }
                        MouseEventKind::ScrollDown => {
                            st.scroll_offset = st.scroll_offset.saturating_add(3);
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }

        // Check if wrapped child exited
        if let Some(child) = child_opt.as_mut() {
            if let Ok(Some(_)) = child.try_wait() {
                child_exited_early = true;
                break;
            }
        }
    }

    // Cleanly restore terminal
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen, DisableMouseCapture)?;
    terminal.show_cursor()?;

    if child_exited_early {
        let st = dash.lock();
        eprintln!("\n[weapp-shadow] 构建进程已退出，最后日志如下：");
        let start = st.build_lines.len().saturating_sub(25);
        for line in &st.build_lines[start..] {
            eprintln!("  {}", line);
        }
    }

    if let Some(mut child) = child_opt {
        let _ = child.kill().await;
    }
    watch_task.abort();

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    #[test]
    fn test_copy_recent_files_filters_by_mtime() {
        let root = std::env::temp_dir().join(format!("ws-copy-test-{}", std::process::id()));
        let src = root.join("src");
        let dst = root.join("dst");
        std::fs::create_dir_all(src.join("images")).unwrap();
        std::fs::write(src.join("images/a.png"), b"a").unwrap();
        std::fs::write(src.join("b.txt"), b"b").unwrap();

        let copied = copy_recent_files(&src, &dst, SystemTime::now()).unwrap();
        assert_eq!(copied, 2);
        assert!(dst.join("images/a.png").exists());
        assert!(dst.join("b.txt").exists());

        // since 在未来时不应复制任何文件
        let dst2 = root.join("dst2");
        let copied2 =
            copy_recent_files(&src, &dst2, SystemTime::now() + Duration::from_secs(3600)).unwrap();
        assert_eq!(copied2, 0);
        assert!(!dst2.exists() || std::fs::read_dir(&dst2).unwrap().next().is_none());

        let _ = std::fs::remove_dir_all(&root);
    }
}
