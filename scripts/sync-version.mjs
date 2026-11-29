import { readFile, writeFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = fileURLToPath(new URL('../', import.meta.url));

async function readJson(file) {
  return JSON.parse(await readFile(path.join(root, file), 'utf8'));
}

async function main() {
  const pkg = await readJson('package.json');
  const version = pkg.version;
  if (!/^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error(`package.json 的版本号无效：${version}`);
  }

  const packageLock = await readJson('package-lock.json');
  packageLock.version = version;
  if (packageLock.packages?.['']) packageLock.packages[''].version = version;
  await writeFile(path.join(root, 'package-lock.json'), `${JSON.stringify(packageLock, null, 2)}\n`);

  const tauriConfigPath = path.join(root, 'src-tauri/tauri.conf.json');
  const tauriConfig = await readFile(tauriConfigPath, 'utf8');
  const syncedTauriConfig = tauriConfig.replace(
    /^(\s*"version"\s*:\s*)"[^"]+"/m,
    `$1"${version}"`,
  );
  await writeFile(tauriConfigPath, syncedTauriConfig);

  const cargoPath = path.join(root, 'src-tauri/Cargo.toml');
  const cargo = await readFile(cargoPath, 'utf8');
  const packageSection = cargo.match(/^\[package\]\s*([\s\S]*?)(?=^\[|\s*$)/m)?.[1];
  if (!packageSection) throw new Error('src-tauri/Cargo.toml 缺少 [package] 配置');
  const syncedCargo = cargo.replace(
    /^(\[package\][\s\S]*?^version\s*=\s*)"[^"]+"/m,
    `$1"${version}"`,
  );
  await writeFile(cargoPath, syncedCargo);

  const cargoLockPath = path.join(root, 'src-tauri/Cargo.lock');
  const cargoLock = await readFile(cargoLockPath, 'utf8');
  const syncedCargoLock = cargoLock.replace(
    /(\[\[package\]\]\r?\nname = "autobiubiu"\r?\n)version = "[^"]+"/,
    `$1version = "${version}"`,
  );
  await writeFile(cargoLockPath, syncedCargoLock);

  console.log(`版本已同步为 ${version}`);
}

main().catch((error) => {
  console.error(error.message);
  process.exitCode = 1;
});
