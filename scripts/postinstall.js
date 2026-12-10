#!/usr/bin/env node
'use strict';

const fs = require('fs');
const path = require('path');
const https = require('https');
const http = require('http');
const { execFileSync } = require('child_process');

const pkg = require('../package.json');
const rootDir = path.resolve(__dirname, '..');
const isWin = process.platform === 'win32';
const binName = isWin ? 'weapp-shadow.exe' : 'weapp-shadow';
const platformKey = `${process.platform}-${process.arch}`;
const targetDir = path.join(rootDir, 'bin', 'native', platformKey);
const targetBin = path.join(targetDir, binName);

const ASSET_MAP = {
  'darwin-arm64': 'weapp-shadow-macos-arm64.tar.gz',
  'darwin-x64': 'weapp-shadow-macos-x64.tar.gz',
  'win32-x64': 'weapp-shadow-windows-x64.zip',
  'linux-x64': 'weapp-shadow-linux-x64.tar.gz'
};

if (process.argv.includes('--stage-local')) {
  const localRelease = path.join(rootDir, 'target', 'release', binName);
  if (!fs.existsSync(localRelease)) {
    console.error(`[weapp-shadow] 未找到本地编译产物: ${localRelease}`);
    process.exit(1);
  }
  fs.mkdirSync(targetDir, { recursive: true });
  fs.copyFileSync(localRelease, targetBin);
  if (!isWin) {
    fs.chmodSync(targetBin, 0o755);
  }
  console.log(`[weapp-shadow] 已将本地二进制放入 ${targetBin}`);
  process.exit(0);
}

if (process.env.WEAPP_SHADOW_SKIP_DOWNLOAD === '1') {
  process.exit(0);
}

if (fs.existsSync(targetBin)) {
  if (!isWin) {
    try {
      fs.chmodSync(targetBin, 0o755);
    } catch (_) {}
  }
  process.exit(0);
}

const assetName = ASSET_MAP[platformKey];
if (!assetName) {
  console.warn(`[weapp-shadow] 暂未提供 ${platformKey} 预编译包，请使用 Rust 源码编译安装。`);
  process.exit(0);
}

const baseUrl = (
  process.env.WEAPP_SHADOW_DOWNLOAD_BASE ||
  `https://github.com/fangkyi03/weapp-shadow/releases/download/v${pkg.version}`
).replace(/\/+$/, '');
const downloadUrl = `${baseUrl}/${assetName}`;

function download(url, dest, redirects = 0) {
  return new Promise((resolve, reject) => {
    if (redirects > 5) {
      return reject(new Error('Too many redirects'));
    }
    const client = url.startsWith('https://') ? https : http;
    const req = client.get(
      url,
      { headers: { 'User-Agent': `weapp-shadow/${pkg.version}` } },
      (res) => {
        if (res.statusCode >= 300 && res.statusCode < 400 && res.headers.location) {
          res.resume();
          return resolve(download(res.headers.location, dest, redirects + 1));
        }
        if (res.statusCode !== 200) {
          res.resume();
          return reject(new Error(`HTTP ${res.statusCode} (${url})`));
        }
        const file = fs.createWriteStream(dest);
        res.pipe(file);
        file.on('finish', () => file.close(resolve));
        file.on('error', reject);
      }
    );
    req.setTimeout(30000, () => {
      req.destroy(new Error('Download timeout'));
    });
    req.on('error', reject);
  });
}

(async () => {
  fs.mkdirSync(targetDir, { recursive: true });
  const archivePath = path.join(targetDir, assetName);
  try {
    console.log(`[weapp-shadow] 正在下载 ${assetName} ...`);
    await download(downloadUrl, archivePath);
    if (assetName.endsWith('.tar.gz')) {
      execFileSync('tar', ['-xzf', archivePath, '-C', targetDir], { stdio: 'inherit' });
    } else if (assetName.endsWith('.zip')) {
      if (isWin) {
        execFileSync(
          'powershell',
          ['-NoProfile', '-Command', `Expand-Archive -Path "${archivePath}" -DestinationPath "${targetDir}" -Force`],
          { stdio: 'inherit' }
        );
      } else {
        execFileSync('unzip', ['-o', archivePath, '-d', targetDir], { stdio: 'inherit' });
      }
    }
    try {
      fs.unlinkSync(archivePath);
    } catch (_) {}
    if (!isWin && fs.existsSync(targetBin)) {
      fs.chmodSync(targetBin, 0o755);
    }
    console.log(`[weapp-shadow] 安装完成: ${targetBin}`);
  } catch (err) {
    try {
      if (fs.existsSync(archivePath)) fs.unlinkSync(archivePath);
    } catch (_) {}
    console.warn(
      `[weapp-shadow] 自动下载预编译包失败: ${err.message}\n` +
        `如在内网环境，可通过 WEAPP_SHADOW_DOWNLOAD_BASE 指定镜像地址，或安装 Rust 后本地编译。`
    );
  }
})();
