import { rm } from 'node:fs/promises';
import path from 'node:path';

export async function cleanBuildIntermediates({ root, env = process.env }) {
  const targetDir = path.resolve(root, 'src-tauri', env.CARGO_TARGET_DIR || 'target');
  const target = env.CARGO_BUILD_TARGET ? path.basename(env.CARGO_BUILD_TARGET, '.json') : '';
  for (const profile of ['debug', 'release']) {
    for (const directory of ['build', 'deps']) {
      await rm(path.join(targetDir, target, profile, directory), { recursive: true, force: true });
    }
  }
}
