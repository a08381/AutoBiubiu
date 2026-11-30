import { spawn } from 'node:child_process';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { cleanBuildIntermediates } from './clean-build-intermediates.mjs';

const projectRoot = fileURLToPath(new URL('../', import.meta.url));

function run(command, args, options) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { ...options, stdio: 'inherit', windowsHide: true });
    child.once('error', reject);
    child.once('exit', (code, signal) => {
      if (code === 0) resolve();
      else reject(new Error(`${command} 退出失败（${signal || code}）`));
    });
  });
}

export async function buildPack({ root = projectRoot, execute = run, env = process.env } = {}) {
  const buildEnv = { ...env, CARGO_TARGET_DIR: path.resolve(root, 'src-tauri', env.CARGO_TARGET_DIR || 'target') };
  await execute(process.execPath, [path.join(root, 'scripts/tauri.mjs'), 'build', '--no-bundle'], { cwd: root, env: buildEnv });
  await cleanBuildIntermediates({ root, env: buildEnv });
}

async function main() {
  if (process.argv.length > 2) throw new Error('pack 不接受额外参数');
  await buildPack();
}

if (process.argv[1] && pathToFileURL(path.resolve(process.argv[1])).href === import.meta.url) {
  main().catch((error) => {
    console.error(`构建失败：${error.message}`);
    process.exitCode = 1;
  });
}
