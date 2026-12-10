#!/usr/bin/env node
'use strict';

const fs = require('fs');
const os = require('os');
const path = require('path');
const { spawnSync } = require('child_process');

const isWin = process.platform === 'win32';
const binName = isWin ? 'weapp-shadow.exe' : 'weapp-shadow';
const platformKey = `${process.platform}-${process.arch}`;

const candidates = [
  path.join(__dirname, 'native', platformKey, binName),
  path.join(__dirname, 'native', binName),
  path.join(os.homedir(), '.cargo', 'bin', binName)
];

const binPath = candidates.find((p) => fs.existsSync(p));

if (!binPath) {
  console.error(
    `[weapp-shadow] 未找到适用于当前平台 (${platformKey}) 的可执行文件。\n` +
      `请尝试重新安装或手动触发下载：\n` +
      `  npm rebuild weapp-shadow\n` +
      `或从 GitHub Releases 手动下载对应二进制：https://github.com/fangkyi03/weapp-shadow/releases`
  );
  process.exit(1);
}

const result = spawnSync(binPath, process.argv.slice(2), {
  stdio: 'inherit',
  windowsHide: false
});

if (result.error) {
  console.error(`[weapp-shadow] 启动失败: ${result.error.message}`);
  process.exit(1);
}

process.exit(typeof result.status === 'number' ? result.status : 0);
