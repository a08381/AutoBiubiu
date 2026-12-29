import { lstat, readdir, readFile, rm } from 'node:fs/promises';
import path from 'node:path';

const RM_OPTIONS = { recursive: true, force: true, maxRetries: 3, retryDelay: 100 };
const HASHED_DIR_RE = /^(.+)-([0-9a-f]{16})$/;
const DEPS_ENTRY_RE = /^([^.]+)-([0-9a-f]{16})(\..+)?$/;
const INCREMENTAL_ENTRY_RE = /^(.+)-[0-9a-zA-Z]+$/;
const FINGERPRINT_TARGET_RE = /^(?:bin|lib|test|build-script|run-build-script)-.+\.json$/;
const LIB_PREFIX_EXTS = ['.rlib', '.rmeta', '.a', '.so', '.dylib'];
const SELF_TOP_LEVEL_EXTS = ['.dll.lib', '.dll.exp', '.rlib', '.rmeta', '.dylib', '.dll', '.lib', '.pdb', '.so', '.a', '.d'];
const BUILD_OUT_MARKERS = new Set(['out', 'output', 'root-output', 'invoked.timestamp']);

function normalizeName(name) {
  return name.toLowerCase().replaceAll('-', '_');
}

function stripLibPrefix(prefix, ext) {
  const lowerExt = ext.toLowerCase();
  const hasLibPrefix = LIB_PREFIX_EXTS.some((suffix) => lowerExt === suffix || lowerExt.startsWith(`${suffix}.`))
    || lowerExt.endsWith('.rcgu.o')
    || lowerExt.endsWith('.rcgu.bc');
  if (hasLibPrefix && prefix.startsWith('lib') && prefix.length > 3) {
    return prefix.slice(3);
  }
  return prefix;
}

function parseDepsEntryName(name) {
  const match = DEPS_ENTRY_RE.exec(name);
  if (!match) return null;
  const [, rawPrefix, hash, ext = ''] = match;
  return { crateName: stripLibPrefix(rawPrefix, ext), hash, ext };
}

function u64ToHexLE(decimalText) {
  let value = BigInt(decimalText);
  let hex = '';
  for (let i = 0; i < 8; i += 1) {
    hex += Number(value & 0xffn).toString(16).padStart(2, '0');
    value >>= 8n;
  }
  return hex;
}

function u64ToHexBE(decimalText) {
  return BigInt(decimalText).toString(16).padStart(16, '0');
}

function parseFingerprintJson(raw) {
  return JSON.parse(raw, (_key, value, context) => (
    typeof value === 'number' && typeof context?.source === 'string' && /^\d+$/.test(context.source)
      ? context.source
      : value
  ));
}

async function readTextIfExists(filePath) {
  try {
    return await readFile(filePath, 'utf8');
  } catch (error) {
    if (error?.code === 'ENOENT' || error?.code === 'ENOTDIR') return null;
    throw error;
  }
}

async function readDirEntries(dirPath) {
  try {
    return await readdir(dirPath, { withFileTypes: true });
  } catch (error) {
    if (error?.code === 'ENOENT' || error?.code === 'ENOTDIR') return null;
    throw error;
  }
}

async function getSafeMtimeMs(entryPath) {
  try {
    return (await lstat(entryPath)).mtimeMs;
  } catch {
    return 0;
  }
}

function parseCargoTomlNames(content) {
  const packages = [];
  const crates = [];
  let section = '';
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.replace(/#.*$/, '').trim();
    if (!line) continue;
    const sectionMatch = /^\[{1,2}\s*([^\]]+?)\s*\]{1,2}$/.exec(line);
    if (sectionMatch) {
      section = sectionMatch[1];
      continue;
    }
    const nameMatch = /^name\s*=\s*"([^"]+)"/.exec(line);
    if (!nameMatch) continue;
    if (section === 'package') {
      packages.push(nameMatch[1]);
      crates.push(nameMatch[1]);
    } else if (section === 'lib' || section === 'bin') {
      crates.push(nameMatch[1]);
    }
  }
  return { packages, crates };
}

async function readSelfIdentifiers(root) {
  const packages = new Set();
  const crates = new Set();

  const addPackage = (name) => {
    if (typeof name !== 'string' || !name.trim()) return;
    const trimmed = name.trim();
    packages.add(trimmed.toLowerCase());
    packages.add(normalizeName(trimmed));
  };

  const addCrate = (name) => {
    if (typeof name !== 'string' || !name.trim()) return;
    const trimmed = name.trim();
    crates.add(trimmed.toLowerCase());
    crates.add(normalizeName(trimmed));
  };

  const cargoToml = await readTextIfExists(path.join(root, 'src-tauri/Cargo.toml'));
  if (cargoToml) {
    const parsed = parseCargoTomlNames(cargoToml);
    for (const pkg of parsed.packages) addPackage(pkg);
    for (const crate of parsed.crates) addCrate(crate);
  }

  const tauriConfRaw = await readTextIfExists(path.join(root, 'src-tauri/tauri.conf.json'));
  if (tauriConfRaw) {
    try {
      const config = JSON.parse(tauriConfRaw);
      for (const candidate of [config.mainBinaryName, config.productName]) {
        if (typeof candidate === 'string' && candidate.trim()) {
          addCrate(candidate);
          if (!cargoToml) {
            addPackage(candidate);
            addCrate(`${normalizeName(candidate)}_lib`);
          }
        }
      }
    } catch {
      // 忽略损坏配置，继续回退到其他清单文件。
    }
  }

  if (packages.size === 0) {
    const pkgRaw = await readTextIfExists(path.join(root, 'package.json'));
    if (pkgRaw) {
      try {
        const pkg = JSON.parse(pkgRaw);
        if (typeof pkg.name === 'string' && pkg.name.trim()) {
          addPackage(pkg.name);
          addCrate(pkg.name);
          addCrate(`${normalizeName(pkg.name)}_lib`);
        }
      } catch {
        // 忽略损坏配置。
      }
    }
  }

  return {
    isSelfPackage(name) {
      return packages.has(name.toLowerCase()) || packages.has(normalizeName(name));
    },
    isSelfCrate(name) {
      return crates.has(name.toLowerCase()) || crates.has(normalizeName(name));
    },
  };
}

async function readCargoLockCounts(root) {
  const lockText = await readTextIfExists(path.join(root, 'src-tauri/Cargo.lock'));
  if (!lockText) return null;
  const byPackage = new Map();
  const byCrate = new Map();
  const re = /\[\[package\]\]\r?\nname\s*=\s*"([^"]+)"/g;
  for (const match of lockText.matchAll(re)) {
    const pkg = match[1];
    byPackage.set(pkg, (byPackage.get(pkg) || 0) + 1);
    const normalized = normalizeName(pkg);
    byCrate.set(normalized, (byCrate.get(normalized) || 0) + 1);
  }
  return byPackage.size > 0 ? { byPackage, byCrate } : null;
}

function isSelfTopLevelIntermediate(name, selfIds) {
  const lower = name.toLowerCase();
  const ext = SELF_TOP_LEVEL_EXTS.find((suffix) => lower.endsWith(suffix));
  if (!ext) return false;
  const rawBase = name.slice(0, name.length - ext.length);
  if (!rawBase) return false;
  const base = stripLibPrefix(rawBase, ext);
  return selfIds.isSelfCrate(base);
}

function isSelfUnhashedEntry(name, selfIds) {
  const dotIndex = name.indexOf('.');
  const rawBase = dotIndex === -1 ? name : name.slice(0, dotIndex);
  const ext = dotIndex === -1 ? '' : name.slice(dotIndex);
  const base = stripLibPrefix(rawBase, ext);
  return selfIds.isSelfCrate(base) || selfIds.isSelfPackage(base);
}

function isSelfIncrementalEntry(name, selfIds) {
  if (selfIds.isSelfCrate(name) || selfIds.isSelfPackage(name)) return true;
  const match = INCREMENTAL_ENTRY_RE.exec(name);
  return Boolean(match && (selfIds.isSelfCrate(match[1]) || selfIds.isSelfPackage(match[1])));
}

function compareUnitsDesc(a, b) {
  if (b.mtimeMs !== a.mtimeMs) return b.mtimeMs - a.mtimeMs;
  return b.dirName.localeCompare(a.dirName);
}

function buildUnitGroupKey(unit) {
  const primary = unit.targets[0];
  if (!primary) return `${unit.pkg}|unknown`;
  return [
    unit.pkg,
    primary.stem,
    primary.profile || '',
    primary.compileKind || '',
    primary.target || '',
    primary.features || '',
  ].join('|');
}

function capUnitsByLockCount(unitList, lockCounts) {
  if (!lockCounts) return unitList;
  const groups = new Map();
  for (const unit of unitList) {
    const key = buildUnitGroupKey(unit);
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push(unit);
  }
  const kept = [];
  for (const group of groups.values()) {
    const maxKeep = lockCounts.byPackage.get(group[0].pkg) || 1;
    group.sort(compareUnitsDesc);
    kept.push(...group.slice(0, maxKeep));
  }
  return kept;
}

async function scanFingerprintDir(fingerprintDir, selfIds) {
  const entries = await readDirEntries(fingerprintDir);
  if (!entries) return null;

  const unitsByDir = new Map();
  const fpHashIndex = new Map();

  for (const entry of entries) {
    if (!entry.isDirectory() || entry.isSymbolicLink()) continue;
    const parsed = HASHED_DIR_RE.exec(entry.name);
    if (!parsed) continue;
    const [, pkg, hash] = parsed;
    const unitDir = path.join(fingerprintDir, entry.name);
    const files = await readDirEntries(unitDir);
    if (!files) continue;

    const unit = {
      dirName: entry.name,
      pkg,
      hash,
      isSelf: selfIds.isSelfPackage(pkg),
      mtimeMs: await getSafeMtimeMs(unitDir),
      rustc: null,
      targets: [],
      depFpU64s: new Set(),
    };

    const fileNames = new Set(files.filter((f) => f.isFile() && !f.isSymbolicLink()).map((f) => f.name));

    if (fileNames.has('invoked.timestamp')) {
      unit.mtimeMs = Math.max(unit.mtimeMs, await getSafeMtimeMs(path.join(unitDir, 'invoked.timestamp')));
    }

    for (const fileName of fileNames) {
      if (!FINGERPRINT_TARGET_RE.test(fileName)) continue;
      const stem = fileName.slice(0, -'.json'.length);
      const jsonPath = path.join(unitDir, fileName);
      const jsonMtime = await getSafeMtimeMs(jsonPath);
      unit.mtimeMs = Math.max(unit.mtimeMs, jsonMtime);

      let json;
      try {
        json = parseFingerprintJson(await readFile(jsonPath, 'utf8'));
      } catch {
        continue;
      }

      const rustc = typeof json?.rustc === 'string' && json.rustc !== '0' ? json.rustc : null;
      if (rustc) unit.rustc = rustc;

      const targetInfo = {
        stem,
        mtimeMs: jsonMtime,
        rustc,
        profile: typeof json?.profile === 'string' ? json.profile : '',
        compileKind: typeof json?.compile_kind === 'string' ? json.compile_kind : '',
        target: typeof json?.target === 'string' ? json.target : '',
        features: typeof json?.features === 'string' ? json.features : '',
      };
      unit.targets.push(targetInfo);

      if (Array.isArray(json?.deps)) {
        for (const dep of json.deps) {
          if (!Array.isArray(dep) || dep.length < 3) continue;
          const depHash = dep[dep.length - 1];
          if (typeof depHash === 'string' && /^\d+$/.test(depHash)) {
            unit.depFpU64s.add(depHash);
          }
        }
      }

      if (fileNames.has(stem)) {
        const hashPath = path.join(unitDir, stem);
        unit.mtimeMs = Math.max(unit.mtimeMs, await getSafeMtimeMs(hashPath));
        const fpToken = (await readTextIfExists(hashPath))?.trim().toLowerCase();
        if (fpToken && (/^[0-9a-f]{16}$/.test(fpToken) || /^\d+$/.test(fpToken))) {
          if (!fpHashIndex.has(fpToken)) fpHashIndex.set(fpToken, new Set());
          fpHashIndex.get(fpToken).add(entry.name);
        }
      }
    }

    unitsByDir.set(entry.name, unit);
  }

  return unitsByDir.size > 0 ? { unitsByDir, fpHashIndex } : null;
}

function selectActiveThirdPartyUnits(scan, lockCounts, preferredRustc) {
  const allUnits = [...scan.unitsByDir.values()];
  const selfUnits = allUnits.filter((unit) => unit.isSelf && unit.targets.length > 0);
  const thirdPartyUnits = allUnits.filter((unit) => !unit.isSelf);

  let detectedRustc = null;

  // 模式 1：当前 profile 存在本体最新 fingerprint，沿 Cargo 依赖图精确追踪全部活跃第三方中间件。
  if (selfUnits.length > 0) {
    const selfWithRustc = selfUnits.filter((unit) => unit.rustc).sort(compareUnitsDesc);
    detectedRustc = selfWithRustc[0]?.rustc || null;

    const latestByStem = new Map();
    for (const unit of selfUnits) {
      if (detectedRustc && unit.rustc && unit.rustc !== detectedRustc) continue;
      for (const target of unit.targets) {
        const existing = latestByStem.get(target.stem);
        if (!existing || unit.mtimeMs > existing.mtimeMs || (unit.mtimeMs === existing.mtimeMs && unit.dirName > existing.dirName)) {
          latestByStem.set(target.stem, unit);
        }
      }
    }

    const roots = [...new Set(latestByStem.values())];
    const rootDirs = new Set(roots.map((unit) => unit.dirName));
    const visited = new Set(rootDirs);
    const queue = [...roots];
    let totalRootDeps = 0;
    let resolvedRootDeps = 0;

    while (queue.length > 0) {
      const current = queue.shift();
      const isRoot = rootDirs.has(current.dirName);
      for (const depU64 of current.depFpU64s) {
        if (isRoot) totalRootDeps += 1;
        const candidates = [
          scan.fpHashIndex.get(u64ToHexLE(depU64)),
          scan.fpHashIndex.get(u64ToHexBE(depU64)),
          scan.fpHashIndex.get(depU64),
        ];
        let matched = false;
        for (const matchedDirs of candidates) {
          if (!matchedDirs) continue;
          matched = true;
          for (const depDir of matchedDirs) {
            if (visited.has(depDir)) continue;
            visited.add(depDir);
            const depUnit = scan.unitsByDir.get(depDir);
            if (depUnit) queue.push(depUnit);
          }
        }
        if (isRoot && matched) resolvedRootDeps += 1;
      }
    }

    const reachableThirdParty = [...visited]
      .map((dirName) => scan.unitsByDir.get(dirName))
      .filter((unit) => unit && !unit.isSelf);

    // 仅当依赖图成功解析（或本体确实无外部依赖）时启用精确模式；若 Cargo 内部格式变化导致零命中则自动回退。
    if (totalRootDeps === 0 || resolvedRootDeps > 0) {
      const capped = capUnitsByLockCount(reachableThirdParty, lockCounts);
      return {
        detectedRustc,
        keepUnitDirs: new Set(capped.map((unit) => unit.dirName)),
        keepHashes: new Set(capped.map((unit) => unit.hash)),
      };
    }
  }

  // 模式 2A：无本体 fingerprint（如连续打包时的 debug 目录，或无法解析依赖图），安全清理过期工具链/已移除包/多余旧版本。
  let candidates = thirdPartyUnits.filter((unit) => unit.targets.length > 0);
  if (lockCounts) {
    candidates = candidates.filter((unit) => lockCounts.byPackage.has(unit.pkg));
  }

  const rustcLatestMtime = new Map();
  for (const unit of candidates) {
    if (!unit.rustc) continue;
    rustcLatestMtime.set(unit.rustc, Math.max(rustcLatestMtime.get(unit.rustc) || 0, unit.mtimeMs));
  }

  if (rustcLatestMtime.size > 1) {
    const activeRustc = (preferredRustc && rustcLatestMtime.has(preferredRustc))
      ? preferredRustc
      : [...rustcLatestMtime.entries()].sort((a, b) => b[1] - a[1])[0][0];
    candidates = candidates.filter((unit) => !unit.rustc || unit.rustc === activeRustc);
  }

  const kept = capUnitsByLockCount(candidates, lockCounts);
  return {
    detectedRustc,
    keepUnitDirs: new Set(kept.map((unit) => unit.dirName)),
    keepHashes: new Set(kept.map((unit) => unit.hash)),
  };
}

async function classifyBuildDir(dirPath) {
  const children = await readDirEntries(dirPath);
  if (!children) return { kind: 'script', mtimeMs: await getSafeMtimeMs(dirPath) };
  let kind = 'script';
  let mtimeMs = await getSafeMtimeMs(dirPath);
  for (const child of children) {
    if (BUILD_OUT_MARKERS.has(child.name)) kind = 'out';
    mtimeMs = Math.max(mtimeMs, await getSafeMtimeMs(path.join(dirPath, child.name)));
  }
  return { kind, mtimeMs };
}

async function cleanBuildDirectory(buildDir, selfIds, keepHashes, lockCounts) {
  const entries = await readDirEntries(buildDir);
  if (!entries) return;

  if (keepHashes) {
    for (const entry of entries) {
      const entryPath = path.join(buildDir, entry.name);
      const parsed = HASHED_DIR_RE.exec(entry.name);
      if (parsed) {
        const [, pkg, hash] = parsed;
        if (selfIds.isSelfPackage(pkg) || !keepHashes.has(hash)) {
          await rm(entryPath, RM_OPTIONS);
        }
      } else if (isSelfUnhashedEntry(entry.name, selfIds)) {
        await rm(entryPath, RM_OPTIONS);
      }
    }
    return;
  }

  // 模式 2B（无 .fingerprint）：移除本体构建脚本目录，第三方按 (pkg, script/out) 保留最新。
  const groups = new Map();
  for (const entry of entries) {
    const entryPath = path.join(buildDir, entry.name);
    const parsed = HASHED_DIR_RE.exec(entry.name);
    if (!parsed) {
      if (isSelfUnhashedEntry(entry.name, selfIds)) await rm(entryPath, RM_OPTIONS);
      continue;
    }
    const [, pkg, hash] = parsed;
    if (selfIds.isSelfPackage(pkg)) {
      await rm(entryPath, RM_OPTIONS);
      continue;
    }
    const info = entry.isDirectory() && !entry.isSymbolicLink()
      ? await classifyBuildDir(entryPath)
      : { kind: 'file', mtimeMs: await getSafeMtimeMs(entryPath) };
    const key = `${pkg}|${info.kind}`;
    if (!groups.has(key)) groups.set(key, []);
    groups.get(key).push({ dirName: entry.name, pkg, hash, entryPath, mtimeMs: info.mtimeMs });
  }

  for (const group of groups.values()) {
    const maxKeep = lockCounts?.byPackage.get(group[0].pkg) || 1;
    group.sort(compareUnitsDesc);
    for (const stale of group.slice(maxKeep)) {
      await rm(stale.entryPath, RM_OPTIONS);
    }
  }
}

async function cleanDepsDirectory(depsDir, selfIds, keepHashes, lockCounts) {
  const entries = await readDirEntries(depsDir);
  if (!entries) return;

  if (keepHashes) {
    for (const entry of entries) {
      const entryPath = path.join(depsDir, entry.name);
      const parsed = parseDepsEntryName(entry.name);
      if (parsed) {
        if (selfIds.isSelfCrate(parsed.crateName) || !keepHashes.has(parsed.hash)) {
          await rm(entryPath, RM_OPTIONS);
        }
      } else if (isSelfUnhashedEntry(entry.name, selfIds)) {
        await rm(entryPath, RM_OPTIONS);
      }
    }
    return;
  }

  // 模式 2B（无 .fingerprint）：移除本体产物，第三方按 crate + hash 原子分组保留最新。
  const byCrate = new Map();
  for (const entry of entries) {
    const entryPath = path.join(depsDir, entry.name);
    const parsed = parseDepsEntryName(entry.name);
    if (!parsed) {
      if (isSelfUnhashedEntry(entry.name, selfIds)) await rm(entryPath, RM_OPTIONS);
      continue;
    }
    if (selfIds.isSelfCrate(parsed.crateName)) {
      await rm(entryPath, RM_OPTIONS);
      continue;
    }
    const crateKey = normalizeName(parsed.crateName);
    if (!byCrate.has(crateKey)) byCrate.set(crateKey, new Map());
    const byHash = byCrate.get(crateKey);
    if (!byHash.has(parsed.hash)) {
      byHash.set(parsed.hash, { dirName: parsed.hash, paths: [], mtimeMs: 0 });
    }
    const bucket = byHash.get(parsed.hash);
    bucket.paths.push(entryPath);
    bucket.mtimeMs = Math.max(bucket.mtimeMs, await getSafeMtimeMs(entryPath));
  }

  for (const [crateKey, byHash] of byCrate.entries()) {
    const maxKeep = Math.max(1, lockCounts?.byCrate.get(crateKey) || 1);
    const hashes = [...byHash.values()].sort(compareUnitsDesc);
    for (const stale of hashes.slice(maxKeep)) {
      for (const filePath of stale.paths) {
        await rm(filePath, RM_OPTIONS);
      }
    }
  }
}

async function cleanIncrementalDirectory(incrementalDir, selfIds) {
  const entries = await readDirEntries(incrementalDir);
  if (!entries) return;
  let remaining = 0;
  for (const entry of entries) {
    if (isSelfIncrementalEntry(entry.name, selfIds)) {
      await rm(path.join(incrementalDir, entry.name), RM_OPTIONS);
    } else {
      remaining += 1;
    }
  }
  if (remaining === 0) {
    await rm(incrementalDir, RM_OPTIONS);
  }
}

async function cleanProfile({ profileDir, selfIds, lockCounts, preferredRustc }) {
  const topEntries = await readDirEntries(profileDir);
  if (!topEntries) return { detectedRustc: null };

  const fingerprintDir = path.join(profileDir, '.fingerprint');
  const scan = await scanFingerprintDir(fingerprintDir, selfIds);
  const selection = scan ? selectActiveThirdPartyUnits(scan, lockCounts, preferredRustc) : null;

  if (selection) {
    const fpEntries = await readDirEntries(fingerprintDir);
    if (fpEntries) {
      for (const entry of fpEntries) {
        if (!selection.keepUnitDirs.has(entry.name)) {
          await rm(path.join(fingerprintDir, entry.name), RM_OPTIONS);
        }
      }
    }
  }

  await cleanBuildDirectory(path.join(profileDir, 'build'), selfIds, selection?.keepHashes || null, lockCounts);
  await cleanDepsDirectory(path.join(profileDir, 'deps'), selfIds, selection?.keepHashes || null, lockCounts);
  await cleanIncrementalDirectory(path.join(profileDir, 'incremental'), selfIds);

  // 清理顶层本体非最终产物（如 staticlib/cdylib/pdb/d），释放硬链接空间；绝不删除 EXE、ZIP、data/ 与 bundle/。
  for (const entry of topEntries) {
    if (!entry.isFile() || entry.isSymbolicLink()) continue;
    if (isSelfTopLevelIntermediate(entry.name, selfIds)) {
      await rm(path.join(profileDir, entry.name), RM_OPTIONS);
    }
  }

  return { detectedRustc: selection?.detectedRustc || null };
}

export async function cleanBuildIntermediates({ root, env = process.env }) {
  const targetDir = path.resolve(root, 'src-tauri', env.CARGO_TARGET_DIR || 'target');
  const target = env.CARGO_BUILD_TARGET ? path.basename(env.CARGO_BUILD_TARGET, '.json') : '';
  const [selfIds, lockCounts] = await Promise.all([
    readSelfIdentifiers(root),
    readCargoLockCounts(root),
  ]);

  let preferredRustc = null;
  // 先处理刚完成构建的 release，提取当前工具链 rustc 哈希供 debug 清理参考。
  for (const profile of ['release', 'debug']) {
    const profileDir = path.join(targetDir, target, profile);
    const { detectedRustc } = await cleanProfile({ profileDir, selfIds, lockCounts, preferredRustc });
    if (detectedRustc && !preferredRustc) preferredRustc = detectedRustc;
  }
}
