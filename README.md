# ⚡ WeApp Shadow (`weapp-shadow`)

**专为解决小程序热更新（Hot Reload / Watch）卡顿打造的 Rust 镜像代理 CLI**（支持 **macOS & Windows**）。

> **核心解决的问题**：在 Taro / uni-app 等大型小程序项目开发时，**每次改代码触发热更新都会一次性产生海量文件变更**，微信开发者工具会持续监听每一次文件变化，进而**反复触发多次编译与主进程 IPC 拥堵**，导致 IDE 严重卡顿甚至假死。`weapp-shadow` 在不改业务代码、不降级微信开发者工具、100% 保留官方 `wx.*` API 的前提下，彻底消除热更新卡顿。

---

## 为什么热更新会这么卡？`weapp-shadow` 如何解决？

在 Taro / Webpack 等工程化小程序项目里，哪怕你只改了一行代码，热更新时也会在 `dist/` 下重写成百上千个分包产物文件（`sub-common/*.js`、`*.js.map` 等）。微信开发者工具一直在监听目录变化，**每来一波文件变更就会触发一次甚至多次重复编译**，同时把海量 `onFileChange` 事件逐条发给 Electron 主进程并狂写日志，瞬间把主进程和 `NodeService` 打满。

`weapp-shadow` 作为一层极轻量的 Rust 代理挡在中间：
1. 监听原项目 `dist/`，通过 **自适应防抖批处理（默认 250ms）** 将数千条文件事件合并为单次批次；
2. 对变动文件计算 **`BLAKE3` 内容哈希**，过滤掉 99.9% 内容未实际变化的重复写入与 `.js.map` 干扰；
3. 只把真正发生内容变化的 1~5 个文件增量同步到同级目录 `./dist-shadow`；
4. 微信开发者工具只需打开 `./dist-shadow`，彻底告别卡顿，且 100% 保留官方模拟器、DevTools、真机调试与所有 `wx.*` API。

---

## 实测性能对比（改动前 vs 改动后）

以下均为真实大型 Taro 项目（`176 MB dist/`、`15,546+` 个产物文件、`58` 个分包，Apple M4 Pro 48GB + 微信开发者工具 `2.02.2611301`）通过 `ps` 与工具日志实测数据：

| 实测指标 | 改动前（直连 `dist/` 触发热更卡死） | 改动后（接入 `weapp-shadow`） | 实际变化 |
| --- | --- | --- | --- |
| **单次热更文件事件数** | `3,118` 次 `onFileChange` | **`1` 个真实变更文件** | 拦截 `3,117` 次无效触发（降噪 **99.97%**） |
| **微信 IDE 主进程（Electron）** | `99.6% ~ 100.9% CPU` / `696 MB`（假死） | **`0.0% ~ 0.9% CPU` / `~78 MB`** | 彻底消除主进程 IPC 死锁 |
| **微信 IDE 编译进程（NodeService）** | `141% ~ 161.6% CPU` / `1.82 ~ 2.63 GB` | **`0.0% CPU` / `~50 MB`**（稳态） | 内存峰值下降 **2.5 GB+** |
| **2 分钟运行日志写入量** | `10.48 ~ 13.1 MB`（满屏 `onFileChange`） | 几乎无刷屏日志 | 消除磁盘与 IPC 洪峰 |
| **工具本地缓存目录体积** | `3.7 GB` | **`799 MB`**（配合 `-c` 清理） | 释放约 **2.9 GB** |
| **`weapp-shadow` 自身开销** | - | **`0.0% ~ 0.7% CPU` / `~16 MB` 内存** | 几乎零负担 |

---

## 安装方式

### 🤖 给 AI 的一句话安装指令（推荐，直接发给 Cursor / Claude / Antigravity）

```text
请帮我安装 https://github.com/fangkyi03/weapp-shadow 的最新 Release（根据我当前的 macOS arm64/x64 或 Windows x64 系统自动下载对应预编译包，macOS 需移除隔离属性并加可执行权限，放入全局 PATH，验证 weapp-shadow --help 可用），然后把我当前小程序项目 package.json 里的 taro/uni-app 开发构建命令用 `weapp-shadow -c -o --debounce-ms 600` 包装起来。
```

---

### 方式一：下载预编译包（无需装 Rust）

前往 [GitHub Releases](https://github.com/fangkyi03/weapp-shadow/releases) 下载对应平台压缩包：

#### macOS（Apple Silicon M1/M2/M3/M4 & Intel）
```bash
# 1. 下载并解压（Apple Silicon 用 arm64，Intel 用 x64）
tar -xzf weapp-shadow-macos-arm64.tar.gz

# 2. 移除 macOS 隔离属性并安装到全局 PATH
xattr -d com.apple.quarantine ./weapp-shadow 2>/dev/null || true
chmod +x ./weapp-shadow
sudo mv ./weapp-shadow /usr/local/bin/weapp-shadow
# (Apple Silicon Homebrew 用户也可放到 /opt/homebrew/bin/weapp-shadow)

# 3. 验证安装成功
weapp-shadow --help
```

#### Windows（x64）
1. 下载 `weapp-shadow-windows-x64.zip` 并解压，得到 `weapp-shadow.exe`。
2. 建议放到固定目录，例如 `C:\Tools\weapp-shadow\weapp-shadow.exe`。
3. 将 `C:\Tools\weapp-shadow` 加入系统环境变量 **Path**：
   - 打开「系统属性 → 高级 → 环境变量 → 系统变量 → Path → 编辑 → 新建」，填入 `C:\Tools\weapp-shadow` 并保存。
4. 重新打开 **Windows Terminal / PowerShell / CMD**，运行验证：
   ```powershell
   weapp-shadow --help
   ```

---

### 方式二：源码编译安装（需要 Rust 工具链）

```bash
git clone https://github.com/fangkyi03/weapp-shadow.git
cd weapp-shadow
cargo build --release --bin weapp-shadow
```

- **macOS**：
  ```bash
  rm -f ~/.cargo/bin/weapp-shadow
  cp target/release/weapp-shadow ~/.cargo/bin/weapp-shadow
  codesign --force --sign - ~/.cargo/bin/weapp-shadow
  ln -sf ~/.cargo/bin/weapp-shadow /opt/homebrew/bin/weapp-shadow
  ```
- **Windows (PowerShell)**：
  ```powershell
  Copy-Item target\release\weapp-shadow.exe "$env:USERPROFILE\.cargo\bin\weapp-shadow.exe" -Force
  ```

---

## 使用方式

### 1. 推荐：无缝接入 `package.json`（透明包装模式）
在你的 Taro / uni-app 项目 `package.json` 的 `scripts` 命令前加上 `weapp-shadow`：

```json
{
  "scripts": {
    "dev:base": "weapp-shadow -c -o taro build --type weapp --watch --env-prefix YX_",
    "build:base": "weapp-shadow -c taro build --type weapp --env-prefix YX_",
    "dev": "npm run dev:base -- --mode dev"
  }
}
```

日常照常运行 `npm run dev` 即可：
- 自动在项目内生成 `./dist-shadow`（与 `dist` 平级）；
- 自动清理微信开发者工具历史缓存（`-c`）；
- 自动拉起微信开发者工具打开 `./dist-shadow`（`-o`）；
- 按 `Ctrl+C` 时自动干净退出 `taro build` 与 Rust 监听进程，无残留僵尸进程。

### 2. 独立监听模式
不想改 `package.json` 时，可直接对任意项目路径启动监听：
```bash
weapp-shadow /path/to/your-miniprogram
```

### 3. 单独一键清理微信开发者工具缓存
```bash
weapp-shadow -c
```

---

## 参数说明

| 参数 | 简写 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--clean-ide-cache` | `-c` | `false` | 清理微信开发者工具编译缓存、网页缓存、日志与崩溃转储（**严格保留登录态、项目列表与已下载基础库**）。支持单独执行 `weapp-shadow -c` |
| `--open` | `-o` | `false` | 自动调用官方 CLI 拉起微信开发者工具并打开 `./dist-shadow`（需在微信开发者工具 `设置 → 安全设置` 开启服务端口） |
| `--debounce-ms <MS>` | - | `250` | 文件变动防抖合并窗口（毫秒）。大项目若构建写入时间较长可适当调大至 `300~500` |
| `--print-path-only` | - | `false` | 仅打印目标项目对应的 `dist-shadow` 绝对路径并退出，适合脚本集成 |
| `--verbose` | `-v` | `false` | 开启底层详细调试日志 |
| `--help` | `-h` | - | 查看帮助信息 |

---

## 交互式 TUI 快捷键

运行时进入全屏绿色交互式监控面板（上方固定显示自身与微信 IDE 实时占用、降噪率与最近更新文件，下方实时滚动构建日志）：

| 快捷键 | 作用 |
| --- | --- |
| `鼠标滚轮` / `↑` `↓` / `j` `k` | 上下滚动查看构建日志 |
| `b` / `G` / `End` | 一键滑到日志最底部并恢复自动跟随 |
| `f` | 切换「自动滚动到底部」开 / 关 |
| `t` / `g` / `Home` | 一键回到日志顶部 |
| `c` | 清空当前屏幕构建日志 |
| `o` | 手动重启并拉起微信开发者工具打开 `./dist-shadow` |
| `q` / `Ctrl+C` | 干净退出并同时结束 `taro build` 与 Rust 监听进程 |

---

## 内置自动化特性

- **自动去重 `.gitignore`**：检测到当前目录是 Git 仓库时，自动检查 `.gitignore`，若未包含 `dist-shadow/` 则自动追加，绝不重复写入。
- **开箱自动防卡顿配置**：自动在 `dist-shadow/project.private.config.json` 中关闭微信开发者工具自带的重复二次编译（`es6 / enhance / postcss / minified: false`）并开启热重载（`compileHotReLoad: true`），任何新项目开箱即流畅。
- **自动清理残留文件（Prune）**：启动时自动清理 `dist-shadow/dist` 中原 `dist/` 已删除的过期哈希文件，防止镜像目录膨胀。
- **跨平台支持**：原生兼容 macOS 与 Windows（自动适配 Windows `cli.bat`、`%LOCALAPPDATA%` 缓存目录及 `cmd /C` 调用 `taro.cmd`）。

---

## GitHub Actions 自动构建与发版

仓库已内置 [.github/workflows/release.yml](.github/workflows/release.yml)：
- 推送形如 `v0.1.0` 的 Git Tag 时，自动在 **macOS (arm64 / x64)** 和 **Windows (x64)** 上跑完单元测试、编译 Release 二进制并自动发布到 GitHub Releases：
  ```bash
  git tag v0.1.0
  git push origin v0.1.0
  ```
- 也支持在 GitHub Actions 页面点击 **Run workflow** 手动触发全平台构建验证。
