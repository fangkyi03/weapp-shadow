# ⚡ WeApp Shadow (`weapp-shadow` / `ws`)

**专为解决小程序热更新（Hot Reload / Watch）卡顿与编译慢打造的 Rust 代理加速 CLI**（支持 **macOS & Windows**）。

> **核心解决的问题**：在 Taro / uni-app 等大型小程序项目开发时，**每次改代码触发热更新都会一次性产生海量文件变更**，微信开发者工具会持续监听每一次文件变化，进而**反复触发多次编译与主进程 IPC 拥堵**，导致 IDE 严重卡顿甚至假死。`weapp-shadow` 在不改业务代码、不改微信开发者工具打开目录（继续使用 `./dist`）、100% 保留官方 `wx.*` API 的前提下，彻底消除热更新卡顿并大幅提升编译速度。

---

## 核心原理

1. **隔离编译输出 → 无感知回写 `./dist`**：包装构建命令时，自动将 Webpack 实际输出重定向到 `~/.weapp-shadow/temp/<项目hash>/`（不污染项目目录，也不修改 `.gitignore`）；Rust 侧通过 **防抖批处理（默认 150ms）+ `BLAKE3` 内容哈希** 过滤掉 95%+ 无效重写与 `.map` 文件，仅将真正变动的文件增量同步到 `./dist/`。微信开发者工具仍直接打开原项目目录，零配置变更。
2. **Turbo 编译加速（`-f`）**：运行时透明注入 Rust SWC（加速 `node_modules` 转译）、Webpack 磁盘持久化缓存（带 `base.wxml` 自动修复与 `maxMemoryGenerations: 1` 内存控制）、Linaria 快速跳过、移除开发态无用 `.map` 与 `autoprefixer`。
3. **按需分包懒编译（`-l`）**：启动时仅编译主包与异步分包，未访问的分包页面先用轻量占位壳顶替，点击访问时自动按需编译并跳转回来。
4. **多项目并发隔离**：按项目路径哈希隔离磁盘缓存、懒编译记忆与专属本地激活端口（`3721..13720`，冲突时自动回退系统空闲端口），`-r` 仅清理当前项目缓存，互不干扰。

---

## 实测性能对比（改动前 vs 改动后）

以下为真实大型 Taro 项目（`176 MB dist/`、`15,546+` 个产物文件、`58` 个分包，Apple M4 Pro + 微信开发者工具 `2.02.2611301`）实测数据：

| 实测指标 | 改动前（直连 `dist/` 触发热更卡死） | 改动后（接入 `weapp-shadow`） | 实际变化 |
| --- | --- | --- | --- |
| **单次热更文件事件数** | `3,118` 次 `onFileChange` | **`1` 个真实变更文件** | 拦截无效触发（降噪 **95% ~ 99.9%**） |
| **带缓存二次编译** | `40s+` | **`1.38s ~ 1.58s`** | 提速 **25x+** |
| **修改业务代码热更** | 卡顿数秒甚至 IDE 假死 | **`~500ms`**（同步耗时 `0ms`） | 丝滑热更 |
| **微信 IDE 主进程（Electron）** | `99.6% ~ 100.9% CPU` / `696 MB`（假死） | **`0.0% ~ 0.9% CPU` / `~78 MB`** | 彻底消除主进程 IPC 死锁 |
| **`weapp-shadow` 自身开销** | - | **`0.0% ~ 0.7% CPU` / `~11~15 MB` 内存** | 几乎零负担 |

---

## 安装方式

### 方式一：npm 全局安装（推荐，无需装 Rust）

安装后会自动注册 **`weapp-shadow`** 和 **`ws`** 两个全局命令：

```bash
# 从 npm 公源安装
npm install -g weapp-shadow

# 或从自定义/公司私源安装
npm install -g weapp-shadow --registry <your-registry-url>

# 验证安装成功
weapp-shadow --help
ws --help
```

> 如处于内网无法直连 GitHub Releases 下载预编译二进制，可通过环境变量指定镜像地址：
> ```bash
> WEAPP_SHADOW_DOWNLOAD_BASE=https://your-mirror/weapp-shadow/v0.1.0 npm install -g weapp-shadow
> ```

### 方式二：下载 GitHub Releases 预编译包

前往 [GitHub Releases](https://github.com/fangkyi03/weapp-shadow/releases) 下载对应平台压缩包：
- **macOS (Apple Silicon / Intel)**：`weapp-shadow-macos-arm64.tar.gz` / `weapp-shadow-macos-x64.tar.gz`
- **Linux (x64, glibc)**：`weapp-shadow-linux-x64.tar.gz`（适合 CI/服务端构建；Alpine/musl 或 arm64 Linux 请用源码编译）
- **Windows (x64)**：`weapp-shadow-windows-x64.zip`

### 方式三：源码编译安装（需要 Rust 工具链）

```bash
git clone https://github.com/fangkyi03/weapp-shadow.git
cd weapp-shadow
cargo install --force --path crates/weapp-shadow
```

---

## 使用方式

### 1. 直接包装运行（推荐）

无论使用 `weapp-shadow` 还是简写 `ws`，**只要不显式传模式参数，默认自动开启全部优化（`-f -l -c -o`）**：

```bash
# 两种写法完全等价
weapp-shadow npm run dev
ws npm run dev

# 如果不想自动拉起微信开发者工具
weapp-shadow --no-open npm run dev

# 如果只想开 Turbo 加速，不开懒编译
weapp-shadow --no-lazy npm run dev
```

也可以直接写进业务项目的 `package.json`：

```json
{
  "scripts": {
    "dev:fast": "weapp-shadow npm run dev"
  }
}
```

### 2. 独立监听模式

不包装构建命令时，可直接对任意项目路径启动镜像监听（输出到 `./dist-shadow`）：

```bash
weapp-shadow /path/to/your-miniprogram
```

### 3. 全量打包（CI / 发布）

`ws build` 用于**一次性全量打包所有分包**：关闭按需分包懒编译（不会再生成占位壳页面），进入非交互模式直接透传构建日志，并把构建进程的退出码透传给 CI。

```bash
# 显式指定构建命令
ws build npm run build:weapp

# 不传命令时，自动读取 package.json 中的构建脚本
# 查找顺序：build:weapp → build:mp-weixin → build:prod → build:production → build
ws build

# 想同时开启 Turbo 加速（SWC / 磁盘缓存），显式加上 -f（选项需写在 build 之前）
ws -f build npm run build:weapp
```

行为说明：

- **全部分包全量编译**：不会挂载懒编译 Loader，`WEAPP_SHADOW_LAZY` 强制为 `0`，即使 CI 环境残留该变量也不会打出占位页面。
- **构建产物完整落盘**：构建结束后等待 Watcher 把最后一批产物镜像回 `dist/`，再对 `dist/` 做一次全量对齐（补齐并清理与本次构建不一致的旧文件），保证 `dist/` 与本次构建结果完全一致；其中 `project.config.json` / `project.private.config.json` 属于微信开发者工具的项目身份文件，永不会被清理。
- **每次构建前清空项目临时目录**，避免上一次构建的残留产物混入本次打包结果。
- **适合 CI**：不进入 TUI、不拉起微信开发者工具、不清理 IDE 缓存，构建失败时以子进程退出码退出（例如 Jenkins / GitHub Actions 直接失败）。

#### CI 持久化缓存（可选，显著加速重复构建）

生产构建可通过 `WEAPP_SHADOW_BUILD_CACHE=1` 开启 Webpack 文件系统缓存（需配合 `-f`）。把 `~/.weapp-shadow` 挂载到宿主机即可在多次 CI 构建之间复用：

```bash
# 第一次（冷缓存）
WEAPP_SHADOW_BUILD_CACHE=1 ws -f build npm run build:weapp
# 第二次（热缓存，实测大幅缩短 build 阶段）
WEAPP_SHADOW_BUILD_CACHE=1 ws -f build npm run build:weapp
```

缓存目录：`~/.weapp-shadow/webpack-cache/<项目hash>`，按 dev/prod 与 lazy/full 分版本，互不污染。Node 17+ 下工具会自动补 `--openssl-legacy-provider`，无需手工设置。

GitHub Actions 示例：

```yaml
- name: Build mini program
  run: npx weapp-shadow build npm run build:weapp
```

### 4. 常用工具命令

```bash
# 仅清理微信开发者工具缓存与日志（保留登录态、项目列表与基础库）
ws -c

# 清空当前项目的 Webpack 磁盘缓存与懒编译分包记忆（不影响其他项目）
ws -r

# 环境体检（检查 Node、SWC、微信开发者工具 CLI、当前项目缓存状态）
ws doctor
```

---

## 参数说明

| 参数 | 简写 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `--fast` / `--no-fast` | `-f` | 包装模式默认开启 | 开启 Turbo 加速（Rust SWC + 磁盘缓存 + 跳过无用 `.map` / `autoprefixer`） |
| `--lazy` / `--no-lazy` | `-l` | 包装模式默认开启 | 开启按需分包懒编译（主包与异步分包正常编译，其他分包点击时再编译） |
| `--clean-ide-cache` / `--no-clean` | `-c` | 包装模式默认开启 | 清理微信开发者工具缓存与日志（严格保留登录态、项目列表与基础库） |
| `--open` / `--no-open` | `-o` | 包装模式默认开启 | 编译完成后自动调用官方 CLI 拉起微信开发者工具 |
| `--reset` | `-r` | `false` | 清空**当前项目**的按需分包记忆与 Webpack 磁盘缓存（不影响其他项目） |
| `--debounce-ms <MS>` | - | `150` | 文件变动防抖合并窗口（毫秒） |
| `--print-path-only` | - | `false` | 仅打印输出目录绝对路径并退出 |
| `--verbose` | `-v` | `false` | 开启底层详细调试日志 |
| `--help` | `-h` | - | 查看帮助信息 |

> 如开发时需要生成业务代码的 `.js.map`，可设置环境变量 `WEAPP_SHADOW_SOURCEMAP=1`。

---

## 交互式 TUI 快捷键

| 快捷键 | 作用 |
| --- | --- |
| `鼠标滚轮` / `↑` `↓` / `j` `k` | 上下滚动查看构建日志 |
| `b` / `G` / `End` | 一键滑到日志最底部并恢复自动跟随 |
| `f` | 切换「自动滚动到底部」开 / 关 |
| `t` / `g` / `Home` | 一键回到日志顶部 |
| `c` | 清空当前屏幕构建日志 |
| `o` | 手动重启并拉起微信开发者工具 |
| `q` / `Ctrl+C` | 干净退出并同时结束子构建进程与监听进程 |

---

## 发布到 npm（公司源 + npm 公源）

仓库根目录已提供 `package.json` 及双源发布脚本：

```bash
# 1. 登录公司私源（首次需要）
npm login --registry <your-company-registry-url>

# 2. 登录 npm 公源（首次需要）
npm login --registry https://registry.npmjs.org

# 3. 单独发布到公司私源（通过 COMPANY_NPM_REGISTRY 指定地址）
COMPANY_NPM_REGISTRY=<your-company-registry-url> npm run publish:company

# 4. 单独发布到 npm 公源
npm run publish:npm

# 5. 一键双源发布（先发公司私源，再发 npm 公源）
COMPANY_NPM_REGISTRY=<your-company-registry-url> npm run publish:all
```

> **提示**：如果希望发布到公司内网源时**直接内置本机编译好的二进制**（避免内网机器无法访问 GitHub Releases），发布前可先执行 `npm run stage:local` 将 `target/release/weapp-shadow` 打包进 `bin/native/`，再执行 `npm run publish:company`。

---

## GitHub Actions 自动构建与发版

仓库已内置 [.github/workflows/release.yml](.github/workflows/release.yml)：
- 推送形如 `v0.1.0` 的 Git Tag 时，自动在 **macOS (arm64 / x64)** 和 **Windows (x64)** 上跑完单元测试、编译 Release 二进制并发布到 GitHub Releases：
  ```bash
  git tag v0.1.0
  git push origin v0.1.0
  ```
