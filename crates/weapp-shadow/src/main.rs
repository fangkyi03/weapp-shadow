use anyhow::{bail, Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;
use weapp_core::{MiniProgramProject, ShadowSync, WatcherConfig, WatcherHandle};

const GREEN: &str = "\x1b[32m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const BOLD: &str = "\x1b[1m";
const RESET: &str = "\x1b[0m";

#[derive(Parser, Debug)]
#[command(
    name = "weapp-shadow",
    about = "WeApp Shadow — 微信开发者工具防卡顿镜像代理（支持独立监听或包装 taro build 命令）"
)]
struct Args {
    /// 防抖合并窗口（毫秒）
    #[arg(long, default_value_t = 250)]
    debounce_ms: u64,

    /// 仅打印镜像路径并退出
    #[arg(long, default_value_t = false)]
    print_path_only: bool,

    /// 清理微信开发者工具缓存与日志（保留登录态、项目列表与基础库）
    #[arg(short = 'c', long, default_value_t = false)]
    clean_ide_cache: bool,

    /// 自动拉起微信开发者工具打开 dist-shadow
    #[arg(short = 'o', long, default_value_t = false)]
    open: bool,

    /// 显示底层详细调试日志
    #[arg(short, long, default_value_t = false)]
    verbose: bool,

    /// 项目路径（独立模式）或要包装执行的命令（如: taro build --type weapp --watch）
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    rest: Vec<String>,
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

    let mut targets: Vec<PathBuf> = vec![
        base.join("Cache"),
        base.join("Crashpad/completed"),
    ];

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

fn deterministic_shadow_dir(canonical_project: &Path) -> Result<PathBuf> {
    Ok(canonical_project.join("dist-shadow"))
}

fn open_in_wechat_devtools(shadow_root: &Path) {
    #[cfg(target_os = "macos")]
    {
        let cli = "/Applications/wechatwebdevtools.app/Contents/MacOS/cli";
        if Path::new(cli).exists() {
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
    // UTC+8 local display
    let local = (secs + 8 * 3600) % 86400;
    let h = local / 3600;
    let m = (local % 3600) / 60;
    let s = local % 60;
    format!("{:02}:{:02}:{:02}", h, m, s)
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
    "轻量运行中".to_string()
}

fn render_bar(pct: f64) -> String {
    let filled = ((pct / 10.0).round() as usize).min(10);
    let empty = 10 - filled;
    format!("{}{}", "█".repeat(filled), "░".repeat(empty))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    if args.verbose {
        tracing_subscriber::fmt()
            .with_env_filter(EnvFilter::from_default_env().add_directive("info".parse()?))
            .init();
    }

    if args.clean_ide_cache {
        let freed = clean_wechat_devtools_cache()?;
        println!(
            "  {GREEN}✓{RESET} 已清理微信开发者工具缓存与日志 {DIM}(释放 {:.1} MB，保留登录态与基础库){RESET}",
            freed as f64 / (1024.0 * 1024.0)
        );
        if args.rest.is_empty() {
            return Ok(());
        }
    }

    if args.rest.is_empty() {
        bail!("请传入项目路径或要执行的构建命令（或使用 --clean-ide-cache 清理缓存）");
    }

    // Mode detection: if single arg is an existing directory -> standalone mode; else -> command wrapper mode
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
    let shadow_dir = deterministic_shadow_dir(&project.project_dir)?;

    if args.print_path_only {
        println!("{}", shadow_dir.display());
        return Ok(());
    }

    let is_wrapper = wrapped_cmd.is_some();
    // Always clean previous shadow dist on startup; in wrapper mode wait for wrapped build to emit fresh files
    let (shadow, stats) = ShadowSync::init(&project, &shadow_dir, true)?;
    let shadow_name = shadow
        .shadow_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("shadow");

    println!(
        "  {GREEN}{BOLD}⚡ WeApp Shadow{RESET}  {CYAN}./{}{RESET}  {DIM}(已清理旧产物, {} 文件就绪, {:.2}s){RESET}",
        shadow_name,
        stats.copied_files + stats.skipped_unchanged,
        stats.elapsed_ms as f64 / 1000.0
    );

    // In standalone mode, open immediately; in wrapper mode, wait until first build syncs app.json
    if args.open && !is_wrapper {
        open_in_wechat_devtools(&shadow.shadow_root);
    }

    // Ensure dist/ exists before starting watcher (in case user deleted dist/ before npm run dev)
    if !project.miniprogram_dir.exists() {
        std::fs::create_dir_all(&project.miniprogram_dir)?;
    }

    let mut watcher_cfg = WatcherConfig::default();
    watcher_cfg.debounce_ms = args.debounce_ms;
    let watcher = WatcherHandle::start(Arc::clone(&project), watcher_cfg)?;
    let mut rx = watcher.tx.subscribe();
    let open_after_first_build = args.open && is_wrapper;

    let watch_task = tokio::spawn(async move {
        let mut opened = false;
        while let Ok(diff) = rx.recv().await {
            let s = shadow.apply_batch(&diff);
            let synced_total = s.copied_files + s.removed_files;
            if synced_total > 0 {
                let blocked = diff.raw_events.saturating_sub(synced_total);
                let pct = if diff.raw_events > 0 {
                    (blocked as f64 / diff.raw_events as f64) * 100.0
                } else {
                    0.0
                };
                let bar = render_bar(pct);
                let usage = self_resource_usage();
                println!();
                println!("  {DIM}╭─{RESET} {GREEN}{BOLD}⚡ WeApp Shadow 增量同步{RESET} {DIM}──────────────────── {} ─╮{RESET}", now_hms());
                println!(
                    "  {DIM}│{RESET}  降噪率: {GREEN}{}{RESET} {BOLD}{:.1}%{RESET}  {DIM}(拦截 {} / 同步 {} · {}ms){RESET}",
                    bar, pct, blocked, synced_total, s.elapsed_ms
                );
                println!("  {DIM}│{RESET}  自身占用: {CYAN}{}{RESET}", usage);
                println!("  {DIM}│{RESET}  更新内容:");
                let mut shown = 0usize;
                for f in &diff.changed_files {
                    if shown >= 5 {
                        break;
                    }
                    println!("  {DIM}│{RESET}    {GREEN}✎{RESET} {}", f);
                    shown += 1;
                }
                for f in &diff.removed_files {
                    if shown >= 5 {
                        break;
                    }
                    println!("  {DIM}│{RESET}    \x1b[31m✕\x1b[0m {}", f);
                    shown += 1;
                }
                let total_listed = diff.changed_files.len() + diff.removed_files.len();
                if total_listed > shown {
                    println!("  {DIM}│    ... 其余 {} 个文件{RESET}", total_listed - shown);
                }
                println!("  {DIM}╰──────────────────────────────────────────────────────────╯{RESET}");
                if open_after_first_build && !opened && shadow.shadow_miniprogram_dir.join("app.json").exists() {
                    opened = true;
                    println!("  {GREEN}➜{RESET} 首次编译已完成，正在自动拉起微信开发者工具...");
                    open_in_wechat_devtools(&shadow.shadow_root);
                }
            }
        }
    });

    if let Some((program, cmd_args)) = wrapped_cmd {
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

        let mut child = child_cmd
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("Failed to launch wrapped command: {}", program))?;

        let status = tokio::select! {
            res = child.wait() => res?,
            _ = tokio::signal::ctrl_c() => {
                let _ = child.kill().await;
                println!("\n  {DIM}已停止构建与监听。{RESET}\n");
                watch_task.abort();
                return Ok(());
            }
        };

        watch_task.abort();
        if !status.success() {
            bail!("Wrapped command exited with status: {}", status);
        }
    } else {
        println!();
        println!("  {GREEN}●{RESET} 监听中... 请在微信开发者工具打开上方 IDE 路径 {DIM}(Ctrl+C 退出){RESET}");
        println!();

        tokio::select! {
            _ = watch_task => {}
            _ = tokio::signal::ctrl_c() => {
                println!("\n  {DIM}已停止监听。{RESET}\n");
            }
        }
    }

    Ok(())
}
