import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';
import test from 'node:test';
import assert from 'node:assert/strict';
import { readVersions, setVersion, tagMatchesVersion, versionsMatch } from './version-files.mjs';

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');

function makeTempTree(initialVersion = '0.1.0') {
  const dir = mkdtempSync(join(tmpdir(), 'swarmdraft-ver-'));
  mkdirSync(join(dir, 'apps/desktop/src-tauri'), { recursive: true });
  writeFileSync(
    join(dir, 'package.json'),
    JSON.stringify(
      { name: 'swarmdraft', version: initialVersion, devDependencies: { eslint: '^9.0.0' } },
      null,
      2,
    ) + '\n',
  );
  writeFileSync(
    join(dir, 'apps/desktop/package.json'),
    JSON.stringify({ name: '@swarmdraft/desktop', version: initialVersion }, null, 2) + '\n',
  );
  writeFileSync(
    join(dir, 'apps/desktop/src-tauri/tauri.conf.json'),
    `{\n  "version": "${initialVersion}",\n  "productName": "swarmDraft"\n}\n`,
  );
  writeFileSync(
    join(dir, 'apps/desktop/src-tauri/Cargo.toml'),
    `[package]\nname = "swarmdraft"\nversion = "${initialVersion}"\n\n[dependencies]\nserde = "1.0"\n`,
  );
  return dir;
}

test('versionsMatch fails when one file differs', () => {
  const dir = makeTempTree();
  try {
    assert.equal(versionsMatch(dir), true);
    const pkg = JSON.parse(readFileSync(join(dir, 'package.json'), 'utf8'));
    pkg.version = '9.9.9';
    writeFileSync(join(dir, 'package.json'), `${JSON.stringify(pkg, null, 2)}\n`);
    assert.equal(versionsMatch(dir), false);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('setVersion rewrites all four and preserves dependency versions', () => {
  const dir = makeTempTree('0.1.0');
  try {
    setVersion(dir, '0.2.0-rc.1');
    const v = readVersions(dir);
    assert.equal(v.rootVer, '0.2.0-rc.1');
    assert.equal(v.desktopVer, '0.2.0-rc.1');
    assert.equal(v.tauriVer, '0.2.0-rc.1');
    assert.equal(v.cargoVer, '0.2.0-rc.1');
    const cargo = readFileSync(join(dir, 'apps/desktop/src-tauri/Cargo.toml'), 'utf8');
    assert.match(cargo, /serde = "1.0"/);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});

test('tagMatchesVersion accepts v prefix and prereleases', () => {
  assert.equal(tagMatchesVersion('v0.1.0', '0.1.0'), true);
  assert.equal(tagMatchesVersion('v0.2.0', '0.1.0'), false);
  assert.equal(tagMatchesVersion('v0.2.0-rc.1', '0.2.0-rc.1'), true);
});

test('check-version CLI passes on repo and rejects tag mismatch', () => {
  const ok = spawnSync(process.execPath, ['scripts/check-version.mjs'], {
    cwd: repoRoot,
    encoding: 'utf8',
  });
  assert.equal(ok.status, 0, ok.stderr);

  const bad = spawnSync(process.execPath, ['scripts/check-version.mjs', '--tag', 'v9.9.9'], {
    cwd: repoRoot,
    encoding: 'utf8',
  });
  assert.notEqual(bad.status, 0);

  const goodTag = spawnSync(
    process.execPath,
    [
      'scripts/check-version.mjs',
      '--tag',
      `v${JSON.parse(readFileSync(resolve(repoRoot, 'package.json'), 'utf8')).version}`,
    ],
    {
      cwd: repoRoot,
      encoding: 'utf8',
    },
  );
  assert.equal(goodTag.status, 0, goodTag.stderr);
});

test('release.yml policy', () => {
  const yml = readFileSync(resolve(repoRoot, '.github/workflows/release.yml'), 'utf8');
  assert.match(yml, /tags:\s*\n\s*- 'v\*'/);
  assert.match(yml, /runs-on:\s*windows-latest/);
  assert.match(yml, /tauri-apps\/tauri-action/);
  assert.match(yml, /TAURI_SIGNING_PRIVATE_KEY/);
  assert.match(yml, /uploadUpdaterJson:\s*true/);
  assert.match(yml, /updaterJsonPreferNsis:\s*true/);
  assert.doesNotMatch(yml, /certificateThumbprint/);
  assert.match(yml, /gh release upload "\$tag" "\$\{files\[@\]\}" --clobber/);
  assert.doesNotMatch(yml, /gh release create/);
  assert.match(yml, /needs: windows-installer/);
  assert.match(
    yml,
    /if: "\$\{\{ always\(\) && \(needs\.windows-installer\.result == 'success' \|\| needs\.windows-installer\.result == 'skipped'\) \}\}"/,
  );
  assert.match(yml, /name: swarmdraft-macos-unsigned\n/);
  assert.doesNotMatch(yml, /swarmdraft-macos-unsigned-\$\{\{/);
  assert.match(yml, /--target universal-apple-darwin/);
  assert.match(yml, /--bundles dmg,app/);
  assert.match(yml, /createUpdaterArtifacts":false/);
  assert.match(yml, /No Apple Developer identity, notarization, hardened runtime/);
  assert.doesNotMatch(yml, /secrets\.APPLE_/);
  assert.match(
    yml,
    /args: --bundles nsis,msi --config "\$\{\{ steps\.authenticode\.outputs\.overlay \}\}"/,
  );
});

test('Authenticode is tag-only and CI stays unsigned', () => {
  const yml = readFileSync(resolve(repoRoot, '.github/workflows/release.yml'), 'utf8');
  const ci = readFileSync(resolve(repoRoot, '.github/workflows/ci.yml'), 'utf8');
  const tauri = readFileSync(resolve(repoRoot, 'apps/desktop/src-tauri/tauri.conf.json'), 'utf8');
  const prepare = readFileSync(resolve(repoRoot, 'scripts/prepare-authenticode.ps1'), 'utf8');
  const sign = readFileSync(resolve(repoRoot, 'scripts/authenticode-sign.ps1'), 'utf8');

  const windows = yml.split('macos-unsigned-dmg:')[0];
  assert.match(windows, /environment:\s*release/);
  assert.match(windows, /id-token:\s*write/);
  assert.match(windows, /contents:\s*write/);
  assert.match(windows, /if: github\.event_name == 'push'/);
  assert.match(windows, /azure\/login@a641126d1b8aa4d1fa005f4f92df94a3a4c4c906 # v3\.1\.0/);
  assert.match(windows, /client-id: \$\{\{ secrets\.AZURE_CLIENT_ID \}\}/);
  assert.match(windows, /tenant-id: \$\{\{ secrets\.AZURE_TENANT_ID \}\}/);
  assert.match(windows, /subscription-id: \$\{\{ secrets\.AZURE_SUBSCRIPTION_ID \}\}/);
  assert.match(windows, /actions\/setup-dotnet@26b0ec14cb23fa6904739307f278c14f94c95bf1 # v5/);
  assert.match(windows, /dotnet-version: '10\.0\.x'/);
  assert.match(windows, /ACS_CLIENT_VERSION: '1\.0\.151'/);
  assert.match(windows, /scripts\/prepare-authenticode\.ps1/);
  assert.equal((windows.match(/uses: azure\/login@/g) || []).length, 1);
  assert.doesNotMatch(yml, /AZURE_CLIENT_SECRET/);
  assert.doesNotMatch(
    yml.split('macos-unsigned-dmg:')[1],
    /azure\/login|AZURE_CLIENT_ID|signCommand/,
  );

  assert.doesNotMatch(ci, /azure\/login/);
  assert.doesNotMatch(ci, /AZURE_CLIENT/);
  assert.doesNotMatch(ci, /signCommand/);
  assert.doesNotMatch(ci, /signtool/);
  assert.doesNotMatch(tauri, /signCommand/);

  assert.match(prepare, /https:\/\/eus\.codesigning\.azure\.net\//);
  assert.match(prepare, /swarmdraft-signing/);
  assert.match(prepare, /swarmdraft-public/);
  assert.match(prepare, /'EnvironmentCredential'/);
  assert.match(prepare, /'WorkloadIdentityCredential'/);
  assert.match(prepare, /'ManagedIdentityCredential'/);
  assert.match(prepare, /'SharedTokenCacheCredential'/);
  assert.match(prepare, /'VisualStudioCredential'/);
  assert.match(prepare, /'VisualStudioCodeCredential'/);
  assert.match(prepare, /'AzurePowerShellCredential'/);
  assert.match(prepare, /'AzureDeveloperCliCredential'/);
  assert.match(prepare, /'InteractiveBrowserCredential'/);
  assert.doesNotMatch(prepare, /'AzureCliCredential'/);
  assert.match(prepare, /10\.0\.22621\.755/);
  assert.match(prepare, /10\.0\.20348/);
  assert.match(prepare, /bin\\x64\\Azure\.CodeSigning\.Dlib\.dll/);
  assert.match(prepare, /signCommand/);
  assert.match(prepare, /'%1'/);
  assert.match(prepare, /ConvertTo-Json -Depth 8/);
  assert.match(prepare, /artifact-signing-metadata\.json/);
  assert.match(prepare, /authenticode-sign\.ps1/);

  assert.match(
    sign,
    /& \$signtool sign \/fd SHA256 \/tr http:\/\/timestamp\.acs\.microsoft\.com \/td SHA256 \/dlib \$dlibFull \/dmdf \$metadata \$File/,
  );
  assert.match(sign, /Azure\.CodeSigning\.Dlib\.dll/);
  assert.match(sign, /x64/);
  assert.match(sign, /SWARMDRAFT_SIGNTOOL/);
  assert.match(sign, /SWARMDRAFT_ACS_DLIB/);
  assert.match(sign, /SWARMDRAFT_ACS_METADATA/);
});

test('git2 vendors OpenSSL for the universal macOS build', () => {
  const cargo = readFileSync(resolve(repoRoot, 'apps/desktop/src-tauri/Cargo.toml'), 'utf8');
  const git2 = cargo.match(/^git2\s*=\s*\{.*\}$/m);
  assert.ok(git2, 'git2 dependency');
  assert.match(git2[0], /"vendored-libgit2"/);
  assert.match(git2[0], /"vendored-openssl"/);

  const rustls = cargo.split('\n').find((line) => line.includes('"rustls-tls"'));
  assert.ok(rustls, 'reqwest rustls-tls dependency');
  assert.match(rustls, /default-features\s*=\s*false/);
  assert.doesNotMatch(rustls, /native-tls/);

  const lock = readFileSync(resolve(repoRoot, 'apps/desktop/src-tauri/Cargo.lock'), 'utf8');
  assert.match(lock, /name = "openssl-src"/);
  const opensslSys = lock.split('name = "openssl-sys"')[1]?.split('[[package]]')[0] ?? '';
  assert.match(opensslSys, /"openssl-src"/);
  assert.equal(lock.startsWith('# This file is automatically @generated by Cargo.'), true);
  assert.match(lock, /^version = 4$/m);
});
