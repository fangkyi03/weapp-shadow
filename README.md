# ⚡ WeApp Shadow (`weapp-shadow`)

**基于 Rust 的微信开发者工具防卡顿镜像代理 CLI**（支持 **macOS & Windows**）。

专为 **Taro / uni-app 等大型小程序项目**（如 15,000+ 编译产物文件、170 MB+ `dist/`）打造：在不修改业务代码、不降级微信开发者工具、100% 保留官方全部 `wx.*` API 与调试能力的前提下，彻底消灭微信开发者工具 `2.x`（Electron）因 `onFileChange` 事件洪峰导致的主进程 100% 卡死问题。

---

## 为什么会卡死？`weapp-shadow` 如何解决？

Taro / Webpack 每次热更新都会一次性重写 `dist/` 下成千上万个 `sub-common/*.js` 与 `.js.map` 文件。微信开发者工具 `2.x` 会将每一次 `onFileChange` 逐条通过 Electron IPC 序列化发给主进程并狂写日志，瞬间把主进程和 `NodeService` 打死。

`weapp-shadow` 作为一层极轻量的 Rust 代理挡在中间：
1. 监听原项目 `dist/`，通过 **自适应防抖批处理（默认 250ms）** 将数千条文件事件合并为单次批次；
2. 对变动文件计算 **`BLAKE3` 内容哈希**，过滤掉 99.9% 内容未实际变化的重复写入与 `.js.map` 干扰；
3. 只把真正发生内容变化的 1~5 个文件增量同步到同级目录 `./dist-shadow`；
4. 微信开发者工具只需打开 `./dist-shadow`，彻底告别卡顿，且 100% 保留官方模拟器、DevTools、真机调试与所有 `wx.*` API。

---

## 实测性能提升

基于真实大型 Taro 项目（`176 MB dist/`、`15,546` 个产物文件、`58` 个分包，Apple M4 Pro + 微信开发者工具 `2.02.x`）实测：

| 核心指标 | 优化前（直连 `dist/`） | 优化后（接入 `weapp-shadow`） | 资源消耗下降 |
| --- | --- | --- | --- |
| **单次构建文件事件数** | `3,118` 次 | **`1` 次** | **下降 3,118 倍（降噪 99.97%）** |
| **Electron 主进程 CPU** | `100.9%`（满载假死） | **`0.9%`** | **下降约 112 倍** |
| **NodeService 编译进程** | `161.6% CPU` / `2.63 GB` | **`0.0% CPU` / `~50 MB`** | **内存下降约 53 倍** |
| **工具本地缓存体积** | `3.7 GB` | **`799 MB`**（配合 `-c`） | **释放约 2.9 GB** |

---

## 安装方式

### 方式一：下载预编译包（GitHub Releases）
前往本仓库 **Releases** 页面下载对应平台压缩包，解压后放到系统 `PATH` 目录即可：
- **macOS (Apple Silicon)**：`weapp-shadow-macos-arm64.tar.gz`
- **macOS (Intel)**：`weapp-shadow-macos-x64.tar.gz`
- **Windows (x64)**：`weapp-shadow-windows-x64.zip`

### 方式二：源码编译安装（需要 Rust 工具链）
```bash
git clone https://github.com/fangkyi03/weapp-shadow.git
cd weapp-shadow
cargo build --release --bin weapp-shadow

# macOS 安装到全局 PATH（Apple Silicon 建议重新签名）
rm -f ~/.cargo/bin/weapp-shadow
cp target/release/weapp-shadow ~/.cargo/bin/weapp-shadow
codesign --force --sign - ~/.cargo/bin/weapp-shadow
ln -sf ~/.cargo/bin/weapp-shadow /opt/homebrew/bin/weapp-shadow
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
