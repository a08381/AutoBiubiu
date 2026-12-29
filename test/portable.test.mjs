import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFile, mkdir, mkdtemp, readFile, readdir, rm, utimes, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { cleanBuildIntermediates } from '../scripts/clean-build-intermediates.mjs';
import { buildPortable } from '../scripts/dist.mjs';
import { buildPack } from '../scripts/pack.mjs';

const freshExe = Buffer.from('MZ-current-build');
const oldZip = Buffer.from('previous portable ZIP');
const realArchiver = new URL('../scripts/package-portable.ps1', import.meta.url);

async function fixture(t) {
  const root = await mkdtemp(path.join(tmpdir(), 'AutoBiubiu portable '));
  t.after(() => rm(root, { recursive: true, force: true }));
  const release = path.join(root, 'src-tauri/target/release');
  const archive = path.join(release, 'AutoBiubiu_0.3.2_portable.zip');
  await mkdir(path.join(release, 'data'), { recursive: true });
  await mkdir(path.join(root, 'scripts'));
  await writeFile(path.join(root, 'package.json'), JSON.stringify({ name: 'autobiubiu', version: '0.3.2' }));
  await writeFile(path.join(root, 'src-tauri/tauri.conf.json'), JSON.stringify({ productName: 'AutoBiubiu', mainBinaryName: 'AutoBiubiu', version: '0.3.2' }));
  await writeFile(path.join(root, 'src-tauri/Cargo.toml'), [
    '[package]',
    'name = "autobiubiu"',
    'version = "0.3.2"',
    '',
    '[lib]',
    'name = "autobiubiu_lib"',
    'crate-type = ["staticlib", "cdylib", "rlib"]',
  ].join('\n'));
  await writeFile(path.join(root, 'src-tauri/Cargo.lock'), [
    'version = 4',
    '',
    '[[package]]',
    'name = "autobiubiu"',
    'version = "0.3.2"',
    '',
    '[[package]]',
    'name = "serde"',
    'version = "1.0.219"',
    '',
    '[[package]]',
    'name = "windows-sys"',
    'version = "0.52.0"',
    '',
    '[[package]]',
    'name = "windows-sys"',
    'version = "0.61.2"',
    '',
    '[[package]]',
    'name = "libc"',
    'version = "0.2.170"',
    '',
    '[[package]]',
    'name = "tauri-build"',
    'version = "2.5.0"',
  ].join('\n'));
  await writeFile(path.join(release, 'AutoBiubiu.exe'), 'MZ-stale-build');
  await writeFile(path.join(release, 'data/settings.json'), 'PRIVATE-FIXTURE-DO-NOT-PACK');
  await writeFile(archive, oldZip);
  await copyFile(realArchiver, path.join(root, 'scripts/package-portable.ps1'));
  return { root, release, archive };
}

function runner({ onBuild, onArchive } = {}) {
  const calls = [];
  const execute = async (command, args, options) => {
    calls.push({ command, args, options });
    if (command === process.execPath) {
      assert.deepEqual(args, [path.join(options.cwd, 'scripts/tauri.mjs'), 'build', '--no-bundle']);
      if (onBuild) return onBuild(args, options);
      const target = options.env.CARGO_BUILD_TARGET ? path.basename(options.env.CARGO_BUILD_TARGET, '.json') : '';
      const release = path.join(options.env.CARGO_TARGET_DIR, target, 'release');
      await mkdir(release, { recursive: true });
      await writeFile(path.join(release, 'AutoBiubiu.exe'), freshExe);
      return;
    }
    assert.equal(command, 'powershell.exe');
    if (onArchive) return onArchive(command, args, options);
    const source = args[args.indexOf('-Source') + 1];
    const destination = args[args.indexOf('-Destination') + 1];
    const entryName = args[args.indexOf('-EntryName') + 1];
    assert.deepEqual(await readdir(source), ['AutoBiubiu']);
    assert.deepEqual(await readdir(path.join(source, 'AutoBiubiu')), ['AutoBiubiu.exe']);
    const bytes = await readFile(path.join(source, entryName));
    assert.deepEqual(bytes, freshExe);
    await writeFile(destination, JSON.stringify({ entryName, executable: bytes.toString('utf8') }));
  };
  return { execute, calls };
}

function options(root, execute, extra = {}) {
  return { root, execute, env: {}, platform: 'win32', ...extra };
}

function u64HexLE(decimalText) {
  let n = BigInt(decimalText);
  let hex = '';
  for (let i = 0; i < 8; i += 1) {
    hex += Number(n & 0xffn).toString(16).padStart(2, '0');
    n >>= 8n;
  }
  return hex;
}

async function writeFingerprintUnit(profileDir, {
  pkg,
  unitHash,
  stem,
  fpU64,
  rustc = '17224161603147387896',
  profile = '2477126214476020920',
  compileKind = '0',
  target = '12812136000324506373',
  features = '["default"]',
  deps = [],
  mtimeSec = 1_700_000_100,
}) {
  const dir = path.join(profileDir, '.fingerprint', `${pkg}-${unitHash}`);
  await mkdir(dir, { recursive: true });
  const depsJson = deps
    .map(([name, depFpU64]) => `[1000000000000000001,${JSON.stringify(name)},false,${depFpU64}]`)
    .join(',');
  const jsonText = `{"rustc":${rustc},"features":${JSON.stringify(features)},"target":${target},"profile":${profile},"path":1,"deps":[${depsJson}],"local":[],"rustflags":[],"metadata":1,"config":1,"compile_kind":${compileKind}}`;
  const jsonPath = path.join(dir, `${stem}.json`);
  const hashPath = path.join(dir, stem);
  const tsPath = path.join(dir, 'invoked.timestamp');
  await writeFile(jsonPath, jsonText);
  await writeFile(hashPath, u64HexLE(fpU64));
  await writeFile(tsPath, '');
  const time = new Date(mtimeSec * 1000);
  await utimes(jsonPath, time, time);
  await utimes(hashPath, time, time);
  await utimes(tsPath, time, time);
  await utimes(dir, time, time);
  return dir;
}

async function createIntermediates(root, target = 'target') {
  const removed = [];
  const kept = [];
  const currentRustc = '17224161603147387896';
  const oldRustc = '11111111111111111111';

  for (const profile of ['debug', 'release']) {
    const profileDir = path.join(root, 'src-tauri', target, profile);
    const depsDir = path.join(profileDir, 'deps');
    const buildDir = path.join(profileDir, 'build');
    const incDir = path.join(profileDir, 'incremental');
    await mkdir(depsDir, { recursive: true });
    await mkdir(buildDir, { recursive: true });
    await mkdir(incDir, { recursive: true });

    // 最新活跃第三方依赖：多版本 windows-sys (0.52 + 0.61)、host/target 双份 serde、带 build.rs 的 tauri-build 与 libc
    const fpSerdeTarget = '10000000000000000101';
    const fpSerdeHost = '10000000000000000102';
    const fpWin52 = '10000000000000000103';
    const fpWin61 = '10000000000000000104';
    const fpLibc = '10000000000000000105';
    const fpTauriBuildScript = '10000000000000000106';
    const fpTauriBuildRun = '10000000000000000107';
    const fpTauriBuildLib = '10000000000000000108';
    const fpSelfBuildScript = '10000000000000000201';
    const fpSelfBuildRun = '10000000000000000202';
    const fpSelfLib = '10000000000000000203';
    const fpSelfBin = '10000000000000000204';
    const fpStaleSerde = '10000000000000000901';
    const fpRemovedCrate = '10000000000000000902';

    const keptFpDirs = [
      await writeFingerprintUnit(profileDir, { pkg: 'serde', unitHash: 'aaaa000000000001', stem: 'lib-serde', fpU64: fpSerdeTarget, rustc: currentRustc, profile: '101', mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'serde', unitHash: 'aaaa000000000002', stem: 'lib-serde', fpU64: fpSerdeHost, rustc: currentRustc, profile: '202', features: '["std"]', mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'windows-sys', unitHash: 'aaaa000000000003', stem: 'lib-windows_sys', fpU64: fpWin52, rustc: currentRustc, mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'windows-sys', unitHash: 'aaaa000000000004', stem: 'lib-windows_sys', fpU64: fpWin61, rustc: currentRustc, mtimeSec: 201 }),
      await writeFingerprintUnit(profileDir, { pkg: 'libc', unitHash: 'aaaa000000000005', stem: 'lib-libc', fpU64: fpLibc, rustc: currentRustc, mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'tauri-build', unitHash: 'aaaa000000000006', stem: 'build-script-build-script-build', fpU64: fpTauriBuildScript, rustc: currentRustc, profile: '202', mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'tauri-build', unitHash: 'aaaa000000000007', stem: 'run-build-script-build-script-build', fpU64: fpTauriBuildRun, rustc: '0', deps: [['build_script_build', fpTauriBuildScript]], mtimeSec: 200 }),
      await writeFingerprintUnit(profileDir, { pkg: 'tauri-build', unitHash: 'aaaa000000000008', stem: 'lib-tauri_build', fpU64: fpTauriBuildLib, rustc: currentRustc, profile: '202', deps: [['serde', fpSerdeHost], ['build_script_build', fpTauriBuildRun]], mtimeSec: 200 }),
    ];
    const removedFpDirs = [
      await writeFingerprintUnit(profileDir, { pkg: 'serde', unitHash: 'bbbb000000000001', stem: 'lib-serde', fpU64: fpStaleSerde, rustc: oldRustc, mtimeSec: 100 }),
      await writeFingerprintUnit(profileDir, { pkg: 'legacy-removed', unitHash: 'bbbb000000000002', stem: 'lib-legacy_removed', fpU64: fpRemovedCrate, rustc: currentRustc, mtimeSec: 150 }),
      await writeFingerprintUnit(profileDir, { pkg: 'autobiubiu', unitHash: 'cccc000000000001', stem: 'build-script-build-script-build', fpU64: fpSelfBuildScript, rustc: currentRustc, profile: '202', deps: [['tauri_build', fpTauriBuildLib]], mtimeSec: 300 }),
      await writeFingerprintUnit(profileDir, { pkg: 'autobiubiu', unitHash: 'cccc000000000002', stem: 'run-build-script-build-script-build', fpU64: fpSelfBuildRun, rustc: '0', deps: [['build_script_build', fpSelfBuildScript]], mtimeSec: 300 }),
      await writeFingerprintUnit(profileDir, { pkg: 'autobiubiu', unitHash: 'cccc000000000003', stem: 'lib-autobiubiu_lib', fpU64: fpSelfLib, rustc: currentRustc, deps: [['serde', fpSerdeTarget], ['windows_sys', fpWin52], ['windows_sys', fpWin61], ['libc', fpLibc], ['build_script_build', fpSelfBuildRun]], mtimeSec: 300 }),
      await writeFingerprintUnit(profileDir, { pkg: 'autobiubiu', unitHash: 'cccc000000000004', stem: 'bin-autobiubiu', fpU64: fpSelfBin, rustc: currentRustc, deps: [['autobiubiu_lib', fpSelfLib]], mtimeSec: 300 }),
    ];
    kept.push(...keptFpDirs);
    removed.push(...removedFpDirs);

    const keptDeps = [
      'libserde-aaaa000000000001.rlib',
      'serde-aaaa000000000001.d',
      'libserde-aaaa000000000002.rlib',
      'libwindows_sys-aaaa000000000003.rlib',
      'libwindows_sys-aaaa000000000004.rlib',
      'liblibc-aaaa000000000005.rlib',
      'libc-aaaa000000000005.d',
      'libtauri_build-aaaa000000000008.rlib',
    ];
    const removedDeps = [
      'libserde-bbbb000000000001.rlib',
      'serde-bbbb000000000001.d',
      'liblegacy_removed-bbbb000000000002.rlib',
      'libautobiubiu_lib-cccc000000000003.rlib',
      'autobiubiu_lib-cccc000000000003.lib',
      'autobiubiu_lib-cccc000000000003.pdb',
      'autobiubiu-cccc000000000004.exe',
      'autobiubiu-cccc000000000004.d',
    ];
    for (const file of keptDeps) {
      const filePath = path.join(depsDir, file);
      await writeFile(filePath, 'kept-dep');
      kept.push(filePath);
    }
    for (const file of removedDeps) {
      const filePath = path.join(depsDir, file);
      await writeFile(filePath, 'removed-dep');
      removed.push(filePath);
    }

    const keptBuilds = [
      ['tauri-build-aaaa000000000006', 'build-script-build.exe'],
      ['tauri-build-aaaa000000000007', 'out'],
    ];
    const removedBuilds = [
      ['tauri-build-bbbb000000000009', 'out'],
      ['autobiubiu-cccc000000000001', 'build-script-build.exe'],
      ['autobiubiu-cccc000000000002', 'out'],
    ];
    for (const [dirName, marker] of keptBuilds) {
      const dirPath = path.join(buildDir, dirName);
      await mkdir(dirPath, { recursive: true });
      await writeFile(path.join(dirPath, marker), 'kept-build');
      kept.push(dirPath);
    }
    for (const [dirName, marker] of removedBuilds) {
      const dirPath = path.join(buildDir, dirName);
      await mkdir(dirPath, { recursive: true });
      await writeFile(path.join(dirPath, marker), 'removed-build');
      removed.push(dirPath);
    }

    const selfIncDir = path.join(incDir, 'autobiubiu_lib-1abc2def3ghi');
    await mkdir(selfIncDir, { recursive: true });
    await writeFile(path.join(selfIncDir, 'dep-graph.bin'), 'inc');
    removed.push(selfIncDir);

    for (const topFile of ['autobiubiu_lib.lib', 'autobiubiu_lib.dll', 'autobiubiu.pdb', 'AutoBiubiu.d']) {
      const topPath = path.join(profileDir, topFile);
      await writeFile(topPath, 'self-top-intermediate');
      removed.push(topPath);
    }
  }

  return { removed, kept };
}

async function assertRemoved(entries) {
  for (const entry of entries) {
    await assert.rejects(readFile(entry).catch((error) => (error.code === 'EISDIR' ? readdir(entry) : Promise.reject(error))), { code: 'ENOENT' });
  }
}

async function assertPresent(entries) {
  for (const entry of entries) {
    await readFile(entry).catch((error) => (error.code === 'EISDIR' ? readdir(entry) : Promise.reject(error)));
  }
}

async function noTemporaryFiles(release) {
  assert.ok((await readdir(release)).every(name => !name.startsWith('.portable-')));
}

test('npm dist produces portable ZIPs and preserves the NSIS command separately', async () => {
  const pkg = JSON.parse(await readFile(new URL('../package.json', import.meta.url), 'utf8'));
  assert.equal(pkg.scripts.dist, 'node scripts/dist.mjs');
  assert.equal(pkg.scripts['dist:nsis'], 'node scripts/tauri.mjs build --bundles nsis');
  assert.equal(pkg.scripts.pack, 'node scripts/pack.mjs');
  assert.match(pkg.scripts.test, /test:packaging/);
});

test('keeps application versions and the product executable name in sync', async () => {
  const readSource = relative => readFile(new URL(relative, import.meta.url), 'utf8');
  const pkg = JSON.parse(await readSource('../package.json'));
  const lock = JSON.parse(await readSource('../package-lock.json'));
  const config = JSON.parse(await readSource('../src-tauri/tauri.conf.json'));
  const cargo = await readSource('../src-tauri/Cargo.toml');
  const cargoLock = await readSource('../src-tauri/Cargo.lock');
  assert.equal(config.mainBinaryName, config.productName);
  assert.equal(config.version, pkg.version);
  assert.equal(lock.version, pkg.version);
  assert.equal(lock.packages[''].version, pkg.version);
  assert.equal(cargo.match(/\[package\]\s+name = "autobiubiu"\s+version = "([^"]+)"/)?.[1], pkg.version);
  assert.equal(cargoLock.match(/\[\[package\]\]\s+name = "autobiubiu"\s+version = "([^"]+)"/)?.[1], pkg.version);
});

test('builds first, reproduces the single-EXE folder layout, and excludes local data', async t => {
  const { root, release, archive } = await fixture(t);
  const intermediates = await createIntermediates(root);
  const { execute, calls } = runner();
  assert.equal(await buildPortable(options(root, execute)), archive);
  assert.equal(calls.length, 2);
  assert.equal(calls[0].command, process.execPath);
  assert.equal(calls[1].command, 'powershell.exe');
  assert.deepEqual(JSON.parse(await readFile(archive, 'utf8')), { entryName: 'AutoBiubiu/AutoBiubiu.exe', executable: freshExe.toString('utf8') });
  assert.equal(await readFile(path.join(release, 'data/settings.json'), 'utf8'), 'PRIVATE-FIXTURE-DO-NOT-PACK');
  assert.deepEqual(await readFile(path.join(release, 'AutoBiubiu.exe')), freshExe);
  await assertRemoved(intermediates.removed);
  await assertPresent(intermediates.kept);
  await noTemporaryFiles(release);
});

test('npm pack cleans self and stale intermediates in both profiles while keeping latest third-party caches and release EXE', async t => {
  const { root, release } = await fixture(t);
  const intermediates = await createIntermediates(root);
  const { execute } = runner();
  await buildPack({ root, execute, env: {} });
  assert.deepEqual(await readFile(path.join(release, 'AutoBiubiu.exe')), freshExe);
  await assertRemoved(intermediates.removed);
  await assertPresent(intermediates.kept);
});

test('pack leaves intermediates untouched when the build fails', async t => {
  const { root } = await fixture(t);
  const intermediates = await createIntermediates(root);
  const { execute } = runner({ onBuild: () => { throw new Error('fixture build failed'); } });
  await assert.rejects(buildPack({ root, execute, env: {} }), /fixture build failed/);
  await assertPresent([...intermediates.removed, ...intermediates.kept]);
});

test('uses the configured version rather than hardcoding the old archive name', async t => {
  const { root, release } = await fixture(t);
  await writeFile(path.join(root, 'package.json'), JSON.stringify({ name: 'autobiubiu', version: '0.4.2-beta.1' }));
  await writeFile(path.join(root, 'src-tauri/tauri.conf.json'), JSON.stringify({ productName: 'AutoBiubiu', mainBinaryName: 'AutoBiubiu', version: '0.4.2-beta.1' }));
  const { execute } = runner();
  assert.equal(await buildPortable(options(root, execute)), path.join(release, 'AutoBiubiu_0.4.2-beta.1_portable.zip'));
});

test('respects an explicit Cargo output directory and target without packing a stale default EXE', async t => {
  const { root, release } = await fixture(t);
  const { execute } = runner();
  const env = { CARGO_TARGET_DIR: 'custom target', CARGO_BUILD_TARGET: 'x86_64-pc-windows-msvc' };
  const intermediates = await createIntermediates(root, 'custom target/x86_64-pc-windows-msvc');
  const archive = await buildPortable(options(root, execute, { env }));
  assert.equal(archive, path.join(root, 'src-tauri/custom target/x86_64-pc-windows-msvc/release/AutoBiubiu_0.3.2_portable.zip'));
  assert.deepEqual(await readFile(path.join(release, 'AutoBiubiu_0.3.2_portable.zip')), oldZip);
  await assertRemoved(intermediates.removed);
  await assertPresent(intermediates.kept);
});

test('a failed build never packs the existing EXE or overwrites the previous ZIP', async t => {
  const { root, release, archive } = await fixture(t);
  const intermediates = await createIntermediates(root);
  const { execute, calls } = runner({ onBuild: () => { throw new Error('fixture build failed'); } });
  await assert.rejects(buildPortable(options(root, execute)), /fixture build failed/);
  assert.equal(calls.length, 1);
  assert.deepEqual(await readFile(archive), oldZip);
  await assertPresent([...intermediates.removed, ...intermediates.kept]);
  await noTemporaryFiles(release);
});

test('a missing build artifact does not overwrite the previous ZIP', async t => {
  const { root, archive } = await fixture(t);
  const { execute } = runner({ onBuild: async (_args, { env }) => rm(path.join(env.CARGO_TARGET_DIR, 'release/AutoBiubiu.exe')) });
  await assert.rejects(buildPortable(options(root, execute)), { code: 'ENOENT' });
  assert.deepEqual(await readFile(archive), oldZip);
});

test('failed compression preserves the previous ZIP and removes its own staging files', async t => {
  const { root, release, archive } = await fixture(t);
  const { execute } = runner({ onArchive: () => { throw new Error('fixture compression failed'); } });
  await assert.rejects(buildPortable(options(root, execute)), /fixture compression failed/);
  assert.deepEqual(await readFile(archive), oldZip);
  await noTemporaryFiles(release);
});

test('empty compression output is rejected without replacing the previous ZIP', async t => {
  const { root, release, archive } = await fixture(t);
  const { execute } = runner({ onArchive: async (_command, args) => writeFile(args[args.indexOf('-Destination') + 1], '') });
  await assert.rejects(buildPortable(options(root, execute)), /ZIP 为空/);
  assert.deepEqual(await readFile(archive), oldZip);
  await noTemporaryFiles(release);
});

test('mismatched versions and unsafe file names fail before building', async t => {
  const { root } = await fixture(t);
  const { execute, calls } = runner();
  const config = path.join(root, 'src-tauri/tauri.conf.json');
  await writeFile(config, JSON.stringify({ productName: 'AutoBiubiu', version: '0.4.0' }));
  await assert.rejects(buildPortable(options(root, execute)), /版本不一致/);
  await writeFile(config, JSON.stringify({ productName: '../AutoBiubiu', version: '0.3.2' }));
  await assert.rejects(buildPortable(options(root, execute)), /名称或版本无效/);
  assert.equal(calls.length, 0);
});

test('non-Windows execution fails before invoking the build toolchain', async () => {
  const { execute, calls } = runner();
  await assert.rejects(buildPortable(options('/unused', execute, { platform: 'linux' })), /需要在 Windows/);
  assert.equal(calls.length, 0);
});

function powershell(command, args, options) {
  const result = spawnSync(command, args, { ...options, encoding: 'utf8', timeout: 30000 });
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(result.stderr || `PowerShell exit ${result.status}`);
}

for (const pathStyle of ['native separators', 'forward slashes']) {
  test(`Windows archiver produces and hash-verifies a real single-entry ZIP with ${pathStyle}`, { skip: process.platform !== 'win32' }, async t => {
    const { root, release, archive } = await fixture(t);
    const { execute } = runner({ onArchive: (command, args, settings) => {
      if (pathStyle === 'forward slashes') {
        const sourceIndex = args.indexOf('-Source') + 1;
        args[sourceIndex] = args[sourceIndex].replaceAll('\\', '/');
      }
      return powershell(command, args, settings);
    } });
    await buildPortable(options(root, execute, { env: { ...process.env, CARGO_TARGET_DIR: '', CARGO_BUILD_TARGET: '' } }));
    const bytes = await readFile(archive);
    assert.equal(bytes.subarray(0, 2).toString('ascii'), 'PK');
    assert.ok(bytes.length > freshExe.length);
    await noTemporaryFiles(release);
  });
}

test('Windows archiver rejects an extra staged data file and keeps the old ZIP', { skip: process.platform !== 'win32' }, async t => {
  const { root, release, archive } = await fixture(t);
  const { execute } = runner({ onArchive: async (command, args, settings) => {
    const source = args[args.indexOf('-Source') + 1];
    await writeFile(path.join(source, 'AutoBiubiu/private-fixture.json'), 'DO-NOT-PACK');
    powershell(command, args, settings);
  } });
  await assert.rejects(buildPortable(options(root, execute, { env: { ...process.env, CARGO_TARGET_DIR: '', CARGO_BUILD_TARGET: '' } })), /Unexpected portable ZIP contents/);
  assert.deepEqual(await readFile(archive), oldZip);
  await noTemporaryFiles(release);
});

test('consecutive cleanups stay idempotent when debug has no self fingerprint left', async t => {
  const { root } = await fixture(t);
  const intermediates = await createIntermediates(root);
  const debugExe = path.join(root, 'src-tauri/target/debug/AutoBiubiu.exe');
  await writeFile(debugExe, 'MZ-debug-build');

  // 第一次清理：两个 profile 均通过精确依赖图清理本体与过期依赖。
  await cleanBuildIntermediates({ root, env: {} });
  await assertRemoved(intermediates.removed);
  await assertPresent([...intermediates.kept, debugExe]);

  // 模拟再次 pack 仅重编 release，且 Cargo.lock 升级移除了旧工具链残留：debug 无本体 root，不应误删已保留的最新依赖。
  const debugDir = path.join(root, 'src-tauri/target/debug');
  const staleOldRustcFp = await writeFingerprintUnit(debugDir, {
    pkg: 'serde',
    unitHash: 'dddd000000000001',
    stem: 'lib-serde',
    fpU64: '10000000000000000999',
    rustc: '11111111111111111111',
    mtimeSec: 50,
  });
  const staleOldRustcDep = path.join(debugDir, 'deps/libserde-dddd000000000001.rlib');
  await writeFile(staleOldRustcDep, 'old-rustc');

  await cleanBuildIntermediates({ root, env: {} });
  await assertPresent([...intermediates.kept, debugExe]);
  await assertRemoved([staleOldRustcFp, staleOldRustcDep]);
});

test('fallback cleanup without .fingerprint removes self artifacts and keeps latest third-party versions safely', async t => {
  const { root } = await fixture(t);
  const releaseDir = path.join(root, 'src-tauri/target/release');
  const depsDir = path.join(releaseDir, 'deps');
  const buildDir = path.join(releaseDir, 'build');
  await mkdir(depsDir, { recursive: true });
  await mkdir(buildDir, { recursive: true });

  const writeAged = async (filePath, content, sec) => {
    await mkdir(path.dirname(filePath), { recursive: true });
    await writeFile(filePath, content);
    const time = new Date(sec * 1000);
    await utimes(filePath, time, time);
  };

  // 本体产物（应删）
  const selfDepLib = path.join(depsDir, 'libautobiubiu_lib-1111111111111111.rlib');
  const selfDepExe = path.join(depsDir, 'autobiubiu-2222222222222222.exe');
  const selfBuild = path.join(buildDir, 'autobiubiu-3333333333333333/out/res.o');
  await writeAged(selfDepLib, 'self', 300);
  await writeAged(selfDepExe, 'self', 300);
  await writeAged(selfBuild, 'self', 300);

  // libc 前缀边界保护（旧哈希删，新哈希的 .rlib 与 .d 原子保留）
  const oldLibcRlib = path.join(depsDir, 'liblibc-aaaa000000000001.rlib');
  const oldLibcD = path.join(depsDir, 'libc-aaaa000000000001.d');
  const newLibcRlib = path.join(depsDir, 'liblibc-aaaa000000000002.rlib');
  const newLibcD = path.join(depsDir, 'libc-aaaa000000000002.d');
  await writeAged(oldLibcRlib, 'old', 100);
  await writeAged(oldLibcD, 'old', 100);
  await writeAged(newLibcRlib, 'new', 200);
  await writeAged(newLibcD, 'new', 200);

  // Cargo.lock 中 windows-sys 有 2 个版本：3 个哈希时保留最新 2 个、清掉最旧 1 个
  const winOldest = path.join(depsDir, 'libwindows_sys-bbbb000000000001.rlib');
  const winMid = path.join(depsDir, 'libwindows_sys-bbbb000000000002.rlib');
  const winNewest = path.join(depsDir, 'libwindows_sys-bbbb000000000003.rlib');
  await writeAged(winOldest, 'oldest', 100);
  await writeAged(winMid, 'mid', 200);
  await writeAged(winNewest, 'newest', 300);

  // build/ 下同一 crate 的 script 与 out 分别按最新保留，不互相误删
  const scriptOld = path.join(buildDir, 'tauri-build-cccc000000000001/build-script-build.exe');
  const scriptNew = path.join(buildDir, 'tauri-build-cccc000000000002/build-script-build.exe');
  const outOld = path.join(buildDir, 'tauri-build-cccc000000000003/out/gen.rs');
  const outNew = path.join(buildDir, 'tauri-build-cccc000000000004/out/gen.rs');
  await writeAged(scriptOld, 'old', 100);
  await writeAged(scriptNew, 'new', 250);
  await writeAged(outOld, 'old', 120);
  await writeAged(outNew, 'new', 260);
  await utimes(path.dirname(scriptOld), new Date(100 * 1000), new Date(100 * 1000));
  await utimes(path.dirname(scriptNew), new Date(250 * 1000), new Date(250 * 1000));
  await utimes(path.join(buildDir, 'tauri-build-cccc000000000003/out'), new Date(120 * 1000), new Date(120 * 1000));
  await utimes(path.join(buildDir, 'tauri-build-cccc000000000003'), new Date(120 * 1000), new Date(120 * 1000));
  await utimes(path.join(buildDir, 'tauri-build-cccc000000000004/out'), new Date(260 * 1000), new Date(260 * 1000));
  await utimes(path.join(buildDir, 'tauri-build-cccc000000000004'), new Date(260 * 1000), new Date(260 * 1000));

  await cleanBuildIntermediates({ root, env: {} });

  await assertRemoved([
    selfDepLib,
    selfDepExe,
    path.join(buildDir, 'autobiubiu-3333333333333333'),
    oldLibcRlib,
    oldLibcD,
    winOldest,
    path.dirname(scriptOld),
    path.join(buildDir, 'tauri-build-cccc000000000003'),
  ]);
  await assertPresent([
    newLibcRlib,
    newLibcD,
    winMid,
    winNewest,
    scriptNew,
    outNew,
  ]);
});

test('falls back safely instead of wiping third-party caches when fingerprint dependency edges cannot be resolved', async t => {
  const { root } = await fixture(t);
  const releaseDir = path.join(root, 'src-tauri/target/release');
  const depsDir = path.join(releaseDir, 'deps');
  await mkdir(depsDir, { recursive: true });

  const keptFp = await writeFingerprintUnit(releaseDir, {
    pkg: 'serde',
    unitHash: 'eeee000000000001',
    stem: 'lib-serde',
    fpU64: '10000000000000000501',
    mtimeSec: 200,
  });
  const selfFp = await writeFingerprintUnit(releaseDir, {
    pkg: 'autobiubiu',
    unitHash: 'eeee000000000002',
    stem: 'bin-autobiubiu',
    fpU64: '10000000000000000502',
    deps: [['serde', '99999999999999999999']],
    mtimeSec: 300,
  });
  const keptDep = path.join(depsDir, 'libserde-eeee000000000001.rlib');
  const selfDep = path.join(depsDir, 'autobiubiu-eeee000000000002.exe');
  await writeFile(keptDep, 'serde');
  await writeFile(selfDep, 'self');

  await cleanBuildIntermediates({ root, env: {} });

  await assertRemoved([selfFp, selfDep]);
  await assertPresent([keptFp, keptDep]);
});
