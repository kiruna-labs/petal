import { execFileSync } from 'node:child_process';
import { statSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';

const { SENTRY_AUTH_TOKEN, ...checkEnv } = process.env;

function check(file, type, feature) {
  const stat = statSync(file);
  if (!stat.isFile() || !stat.size) throw new Error(`Missing or empty file: ${file}`);
  const info = JSON.parse(execFileSync('sentry-cli', ['debug-files', 'check', '--json', file], {
    env: checkEnv, encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'],
  }));
  if (info.type !== type || !info.is_usable || info.problem) {
    throw new Error(`Unusable ${type} file ${file}: ${info.problem ?? info.type}`);
  }
  if (feature && !info.features.split(', ').includes(feature)) {
    throw new Error(`Missing ${feature} in ${file}`);
  }
  return info.variants;
}

function debugId(variants, arch, windows = false) {
  const matches = variants.filter(v => v.arch === arch);
  const id = matches[0]?.debug_id;
  const parts = /^([a-f\d]{8}-[a-f\d]{4}-[a-f\d]{4}-[a-f\d]{4}-[a-f\d]{12})(-[a-f\d]+)?$/i.exec(id);
  if (matches.length !== 1 || !parts || !/[1-9a-f]/i.test(parts[1]) || !!parts[2] !== windows) {
    throw new Error(`Missing or invalid ${arch} debug ID: ${id}`);
  }
  console.log(`${arch} debug ID: ${id}`);
  return id.toLowerCase();
}

function validate(platform, executable) {
  if (platform === 'macos') {
    // The universal Mach-O provides function names without a separate dSYM.
    const variants = check(executable, 'dsym', 'symtab');
    if (debugId(variants, 'arm64') === debugId(variants, 'x86_64')) {
      throw new Error('Universal executable has duplicate UUIDs');
    }
    return executable;
  }
  if (platform === 'windows' && basename(executable) === 'desktop.exe') {
    const pdb = join(dirname(executable), 'desktop.pdb');
    const codeView = debugId(check(executable, 'pe'), 'x86_64', true);
    if (debugId(check(pdb, 'pdb', 'debug'), 'x86_64', true) !== codeView) {
      throw new Error('desktop.pdb does not match the desktop.exe CodeView debug ID');
    }
    return pdb;
  }
  throw new Error(`Unexpected desktop executable: ${platform} ${executable}`);
}

function main(platform, executable, mode) {
  const file = validate(platform, executable);
  if (mode !== '--upload') return;
  if (!SENTRY_AUTH_TOKEN) {
    throw new Error('::warning::SENTRY_AUTH_TOKEN is missing, skipping desktop symbol upload');
  }

  for (let attempt = 1; attempt <= 2; attempt++) {
    try {
      execFileSync('sentry-cli', [
        'debug-files', 'upload', '--include-sources',
        '--org', 'kiruna-labs', '--project', 'petal-desktop', file,
      ], { stdio: 'inherit' });
      return;
    } catch (error) {
      if (attempt === 2) {
        throw new Error(`::warning::${platform} symbol upload failed twice: ${error.message}`);
      }
      console.error('Symbol upload failed, retrying once');
    }
  }
}

try {
  main(...process.argv.slice(2));
} catch (error) {
  console.error(error.message);
  process.exitCode = 1;
}
