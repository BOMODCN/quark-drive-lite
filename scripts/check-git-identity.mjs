import { execFileSync } from 'node:child_process';

function git(args) {
  return execFileSync('git', args, { encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] }).trim();
}

const [mode, ref] = process.argv.slice(2);
const expected = (process.env.QDL_RELEASE_EMAIL || 'zhcool520@qq.com').toLowerCase();
const emails = mode === '--ci' || mode === '--ref'
  ? git(['show', '-s', '--format=%ae%n%ce', '--end-of-options', ref ?? 'HEAD']).split('\n')
  : ['GIT_AUTHOR_IDENT', 'GIT_COMMITTER_IDENT'].map(key => /<([^>]+)>/.exec(git(['var', key]))?.[1]);
if (emails.length !== 2 || emails.some(email => email?.toLowerCase() !== expected)) {
  throw new Error('Git author or committer differs from the project identity. Check configuration and per-command identity overrides.');
}
console.log('Git author and committer match ' + expected + '.');
