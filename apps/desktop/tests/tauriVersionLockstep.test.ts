// `tauri build` refuses to build a release bundle whenever the npm
// `@tauri-apps/api` or `@tauri-apps/cli` minor version diverges from the
// Rust `tauri` crate in Cargo.lock (e.g. PR #628 bumped npm to 2.13.0 while
// Cargo stayed on 2.12.2, breaking v0.9.40 Windows release). Frontend and Rust
// PR gates do not run `tauri build`, so pin the major.minor lockstep here.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8');

function majorMinor(version: string): string {
  const m = /^(\d+\.\d+)\./.exec(version);
  assert.ok(m, `expected semver version, got ${JSON.stringify(version)}`);
  return m[1]!;
}

function cargoLockPackageVersion(lockText: string, pkgName: string): string {
  const re = new RegExp(
    `\\[\\[package\\]\\]\\r?\\nname = "${pkgName}"\\r?\\nversion = "([^"]+)"`,
    'm'
  );
  const m = re.exec(lockText);
  assert.ok(m, `Cargo.lock must contain package ${pkgName}`);
  return m[1]!;
}

test('Rust tauri crate and npm @tauri-apps/api + @tauri-apps/cli share major.minor', () => {
  const cargoLock = read('../src-tauri/Cargo.lock');
  const pkgLock = JSON.parse(read('../package-lock.json')) as {
    packages: Record<string, { version?: string }>;
  };

  const rustTauri = cargoLockPackageVersion(cargoLock, 'tauri');
  const npmApi = pkgLock.packages['node_modules/@tauri-apps/api']?.version;
  const npmCli = pkgLock.packages['node_modules/@tauri-apps/cli']?.version;

  assert.ok(npmApi, 'package-lock.json must lock node_modules/@tauri-apps/api');
  assert.ok(npmCli, 'package-lock.json must lock node_modules/@tauri-apps/cli');

  assert.equal(
    majorMinor(npmApi),
    majorMinor(rustTauri),
    `@tauri-apps/api (${npmApi}) must share major.minor with Cargo tauri (${rustTauri}) or tauri build fails`
  );
  assert.equal(
    majorMinor(npmCli),
    majorMinor(rustTauri),
    `@tauri-apps/cli (${npmCli}) must share major.minor with Cargo tauri (${rustTauri}) or tauri build fails`
  );
});
