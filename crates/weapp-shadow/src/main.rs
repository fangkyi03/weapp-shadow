use anyhow::{bail, Context, Result};
use clap::Parser;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing_subscriber::EnvFilter;
use weapp_core::{MiniProgramProject, ShadowSync, WatcherConfig, WatcherHandle};

const GREEN: &str = "\x1b[32m";
const BRIGHT_GREEN: &str = "\x1b[92m";
const DIM_GREEN: &str = "\x1b[2;32m";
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

#[derive(Default)]
struct DashboardState {
    shadow_name: String,
    init_files: usize,
    init_ms: u64,
    total_raw_events: usize,
    total_synced: usize,
    last_sync_ms: u64,
    last_sync_time: String,
    last_changed: Vec<String>,
    last_removed: Vec<String>,
    ide_opened: bool,
    build_lines: VecDeque<String>,
}

fn deterministic_shadow_dir(canonical_project: &Path) -> Result<PathBuf> {
    Ok(canonical_project.join("dist-shadow"))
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

fn draw_dashboard(state: &DashboardState) {
    let blocked = state.total_raw_events.saturating_sub(state.total_synced);
    let pct = if state.total_raw_events > 0 {
        (blocked as f64 / state.total_raw_events as f64) * 100.0
    } else {
        100.0
    };
    let bar = render_bar(pct);
    let usage = self_resource_usage();

    let mut out = std::io::stdout().lock();
    // Clear screen & move cursor to top-left
    let _ = write!(out, "\x1b[2J\x1b[H");
    let _ = writeln!(
        out,
        "\n  {GREEN}╭─ {BRIGHT_GREEN}{BOLD}⚡ WeApp Shadow 实时监控{RESET}{GREEN} ─────────────────── {} ─╮{RESET}",
        now_hms()
    );
    let _ = writeln!(
        out,
        "  {GREEN}│{RESET}  镜像目录: {BRIGHT_GREEN}./{}{RESET}  {DIM_GREEN}(初始 {} 文件 · {:.2}s){RESET}",
        state.shadow_name,
        state.init_files,
        state.init_ms as f64 / 1000.0
    );
    let _ = writeln!(
        out,
        "  {GREEN}│{RESET}  自身占用: {BRIGHT_GREEN}{}{RESET}",
        usage
    );
    let _ = writeln!(
        out,
        "  {GREEN}│{RESET}  降噪效果: {BRIGHT_GREEN}{}{RESET} {GREEN}{BOLD}{:.1}%{RESET}  {DIM_GREEN}(累计拦截 {} / 同步 {} · 最近 {}ms){RESET}",
        bar, pct, blocked, state.total_synced, state.last_sync_ms
    );
    let _ = writeln!(
        out,
        "  {GREEN}│{RESET}  IDE 状态: {BRIGHT_GREEN}{}{RESET}",
        if state.ide_opened {
            "已自动拉起微信开发者工具"
        } else {
            "等待首次编译完成后自动拉起..."
        }
    );
    let _ = writeln!(out, "  {GREEN}├─ 最近更新内容 ({}) ───────────────────────────────────{RESET}",
        if state.last_sync_time.is_empty() { "暂无" } else { &state.last_sync_time }
    );
    if state.last_changed.is_empty() && state.last_removed.is_empty() {
        let _ = writeln!(out, "  {GREEN}│{RESET}    {DIM_GREEN}等待文件变动...{RESET}");
    } else {
        let mut shown = 0usize;
        for f in &state.last_changed {
            if shown >= 5 {
                break;
            }
            let _ = writeln!(out, "  {GREEN}│{RESET}    {BRIGHT_GREEN}✎ {}{RESET}", f);
            shown += 1;
        }
        for f in &state.last_removed {
            if shown >= 5 {
                break;
            }
            let _ = writeln!(out, "  {GREEN}│{RESET}    {GREEN}✕ {}{RESET}", f);
            shown += 1;
        }
        let total = state.last_changed.len() + state.last_removed.len();
        if total > shown {
            let _ = writeln!(out, "  {GREEN}│{RESET}    {DIM_GREEN}... 其余 {} 个文件{RESET}", total - shown);
        }
    }
    if !state.build_lines.is_empty() {
        let _ = writeln!(out, "  {GREEN}├─ 构建输出 ──────────────────────────────────────────────{RESET}");
        for line in &state.build_lines {
            let _ = writeln!(out, "  {GREEN}│{RESET}    {DIM_GREEN}{}{RESET}", line);
        }
    }
    let _ = writeln!(out, "  {GREEN}╰─────────────────────────────────────────────────────────╯{RESET}");
    let _ = writeln!(out, "  {DIM_GREEN}● 每秒实时刷新中 · 按 Ctrl+C 退出{RESET}");
    let _ = out.flush();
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
            "  {BRIGHT_GREEN}✓{RESET} {GREEN}已清理微信开发者工具缓存与日志 (释放 {:.1} MB){RESET}",
            freed as f64 / (1024.0 * 1024.0)
        );
        if args.rest.is_empty() {
            return Ok(());
        }
    }

    if args.rest.is_empty() {
        bail!("请传入项目路径或要执行的构建命令（或使用 -c 清理缓存）");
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
    let shadow_dir = deterministic_shadow_dir(&project.project_dir)?;

    if args.print_path_only {
        println!("{}", shadow_dir.display());
        return Ok(());
    }

    let is_wrapper = wrapped_cmd.is_some();
    let (shadow, stats) = ShadowSync::init(&project, &shadow_dir, true)?;
    let shadow_name = shadow
        .shadow_root
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("dist-shadow")
        .to_string();

    let dash = Arc::new(Mutex::new(DashboardState {
        shadow_name,
        init_files: stats.copied_files + stats.skipped_unchanged,
        init_ms: stats.elapsed_ms,
        ide_opened: args.open && !is_wrapper,
        ..Default::default()
    }));

    if args.open && !is_wrapper {
        open_in_wechat_devtools(&shadow.shadow_root);
    }

    if !project.miniprogram_dir.exists() {
        std::fs::create_dir_all(&project.miniprogram_dir)?;
    }

    let mut watcher_cfg = WatcherConfig::default();
    watcher_cfg.debounce_ms = args.debounce_ms;
    let watcher = WatcherHandle::start(Arc::clone(&project), watcher_cfg)?;
    let mut rx = watcher.tx.subscribe();
    let open_after_first_build = args.open && is_wrapper;

    let dash_watch = Arc::clone(&dash);
    let watch_task = tokio::spawn(async move {
        let mut opened = false;
        while let Ok(diff) = rx.recv().await {
            let s = shadow.apply_batch(&diff);
            let synced_total = s.copied_files + s.removed_files;
            if synced_total > 0 {
                let mut st = dash_watch.lock();
                st.total_raw_events += diff.raw_events;
                st.total_synced += synced_total;
                st.last_sync_ms = s.elapsed_ms;
                st.last_sync_time = now_hms();
                st.last_changed = diff.changed_files.clone();
                st.last_removed = diff.removed_files.clone();
                if open_after_first_build && !opened && shadow.shadow_miniprogram_dir.join("app.json").exists() {
                    opened = true;
                    st.ide_opened = true;
                    drop(st);
                    open_in_wechat_devtools(&shadow.shadow_root);
                }
            }
        }
    });

    // Periodic 1s clear-screen refresh
    let dash_ui = Arc::clone(&dash);
    let ui_task = tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let st = dash_ui.lock();
            draw_dashboard(&st);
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
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("Failed to launch wrapped command: {}", program))?;

        if let Some(stdout) = child.stdout.take() {
            let d = Arc::clone(&dash);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = line.trim().to_string();
                    if !clean.is_empty() {
                        let mut st = d.lock();
                        if st.build_lines.len() >= 6 {
                            st.build_lines.pop_front();
                        }
                        st.build_lines.push_back(clean);
                    }
                }
            });
        }
        if let Some(stderr) = child.stderr.take() {
            let d = Arc::clone(&dash);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    let clean = line.trim().to_string();
                    if !clean.is_empty() {
                        let mut st = d.lock();
                        if st.build_lines.len() >= 6 {
                            st.build_lines.pop_front();
                        }
                        st.build_lines.push_back(clean);
                    }
                }
            });
        }

        let status = tokio::select! {
            res = child.wait() => res?,
            _ = tokio::signal::ctrl_c() => {
                let _ = child.kill().await;
                ui_task.abort();
                watch_task.abort();
                println!("\n  {GREEN}已停止构建与监听。{RESET}\n");
                return Ok(());
            }
        };

        ui_task.abort();
        watch_task.abort();
        if !status.success() {
            bail!("Wrapped command exited with status: {}", status);
        }
    } else {
        tokio::select! {
            _ = watch_task => {}
            _ = tokio::signal::ctrl_c() => {
                ui_task.abort();
                println!("\n  {GREEN}已停止监听。{RESET}\n");
            }
        }
    }

    Ok(())
}
