import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { cpSync, existsSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

const ref = process.env.ENGINE_REF;
if (!/^[0-9a-f]{40}$/.test(ref ?? '')) {
  throw new Error('QDL_PRIVATE_ENGINE_REF must be a full, lowercase commit SHA.');
}

if (process.argv[2] === '--preflight') {
  if (!process.env.ENGINE_REPO?.trim() || !process.env.ENGINE_SSH_KEY?.trim()) {
    throw new Error('Private engine repository or read-only SSH key is missing.');
  }
} else {
  const stage = '_qdl_private_engine_stage';
  const engine = join('crates', 'quark-transfer', 'src', 'engine_private');
  const source = join(stage, engine);
  const checkedOut = execFileSync('git', ['-C', stage, 'rev-parse', '--verify', 'HEAD^{commit}'], {
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'ignore'],
  }).trim();
  if (checkedOut !== ref || !existsSync(join(source, 'mod.rs'))) {
    throw new Error('The private checkout is missing or differs from the expected engine commit.');
  }

  rmSync(engine, { recursive: true, force: true });
  cpSync(source, engine, { recursive: true });
  rmSync(stage, { recursive: true });
  const receipt = process.env.BUILD_RECEIPT;
  if (receipt) {
    const fingerprint = createHash('sha256').update('qdl-official-inputs-v2\n' + ref + '\n').digest('hex');
    mkdirSync(dirname(receipt), { recursive: true });
    writeFileSync(receipt, fingerprint + '\n');
  }
  process.stdout.write('Verified and staged the proprietary engine.\n');
}
