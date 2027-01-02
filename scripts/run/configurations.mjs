// Drive the real editor and Run/Debug Configurations dialog via a Go overlay.
// Usage: node scripts/run/configurations.mjs <Lithe checkout> <built backend>
// Alternatively set LITHE_TEST_PLUGIN_DIR to an unpacked package for this OS.
import assert from 'node:assert/strict';
import {copyFileSync, cpSync, mkdirSync, mkdtempSync, rmSync, writeFileSync} from 'node:fs';
import {join, resolve} from 'node:path';
import {fileURLToPath} from 'node:url';
import {runTool} from './process.mjs';

const repository = fileURLToPath(new URL('../../', import.meta.url));
const [, , checkout, binary] = process.argv;
if (!checkout || (!binary && !process.env.LITHE_TEST_PLUGIN_DIR)) {
  throw Error('Expected a desktop checkout and a backend binary or LITHE_TEST_PLUGIN_DIR');
}
const host = resolve(checkout);
const stage = join(repository, '.artifacts/run');
mkdirSync(stage, {recursive: true});
const scratch = mkdtempSync(join(stage, 'configurations-'));
try {
  let pkg = process.env.LITHE_TEST_PLUGIN_DIR;
  if (binary) {
    pkg = join(scratch, 'io.github.lithe-idea.go-support');
    cpSync(join(repository, 'io.github.lithe-idea.go-support'), pkg, {recursive: true});
    mkdirSync(join(pkg, 'bin'), {recursive: true});
    copyFileSync(binary, join(pkg, 'bin/backend'));
  }
  const name = 'go_main_configuration_test.go';
  const overlay = join(scratch, 'overlay.json');
  writeFileSync(overlay, JSON.stringify({Replace: {
    [join(host, 'desktop/internal/workbench', name)]: join(repository, 'e2e/run', name),
  }}));
  const output = await runTool('bash', [
    'scripts/desktop/desktop-go.sh', 'test', '-tags', 'dev', '-race', '-overlay', overlay,
    '-run', '^TestGoMain(Configurations|AtWorkspaceRoot)$', '-count=1', '-v', '-timeout=4m', './internal/workbench',
  ], {
    cwd: host, timeout: 1800000,
    env: {...process.env, LITHE_CORE_PIN: '1', LITHE_GO_MAIN_PACKAGE: resolve(pkg)},
  });
  assert.match(output.toString(), /--- PASS: TestGoMainAtWorkspaceRoot /);
  assert.match(output.toString(), /--- PASS: TestGoMainConfigurations /);
  process.stdout.write(output);
} finally {
  rmSync(scratch, {recursive: true, force: true});
}
