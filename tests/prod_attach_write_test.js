// Production proof that a state-writing action works through the UI: the
// 📎 Attach button on the github tile posts to /attach, which upserts
// state.json — after the state workdir got its own rw bind mount, this used
// to fail with EROFS ("Read-only file system").
//
//   NODE_PATH=<worktree>/node_modules node tests/prod_attach_write_test.js <paste-id>
//
// The project input is set to the record's current project first, so the
// attach is idempotent (attach always overwrites the project field).
const puppeteer = require(process.env.PUPPETEER_PATH || 'puppeteer');

const paste = process.argv[2] || '20261115_161555_github_tile_check_hmupmk7qcv4w';
const base = 'https://solana.solfunmeme.com/pastebin';
const keepProject = process.argv[3] || 'dasl-tile-services';

const fail = (msg) => { console.error('  ❌ ' + msg); process.exitCode = 1; };
const ok = (msg) => console.log('  ✅ ' + msg);

(async () => {
  const browser = await puppeteer.launch({
    headless: 'new',
    args: ['--no-sandbox', '--host-resolver-rules=MAP solana.solfunmeme.com 127.0.0.1'],
  });
  const page = await browser.newPage();
  page.on('pageerror', (e) => console.log('  ⚠ pageerror: ' + e.message));

  await page.goto(`${base}/paste/${paste}`, { waitUntil: 'networkidle2', timeout: 60000 });

  // ── 1. the attach button + project input are on the page ────────────────
  const btn = await page.$(`button[onclick*="'attach'"]`);
  btn ? ok('attach button rendered') : fail('no attach button');
  (await page.$(`#gh-proj-${paste}`)) ? ok('project input rendered') : fail('no #gh-proj input');

  // ── 2. keep the record's current project, click attach ──────────────────
  await page.$eval(`#gh-proj-${paste}`, (el, v) => { el.value = v; }, keepProject);
  await btn.click();

  // ── 3. the output settles on the record, not on an EROFS/HTTP error ─────
  await page.waitForFunction(
    (id) => {
      const pre = document.getElementById('gh-out-' + id);
      return pre && pre.style.display === 'block' && !pre.textContent.startsWith('⌛');
    },
    { timeout: 30000 },
    paste
  );
  const out = await page.$eval(`#gh-out-${paste}`, (el) => el.textContent);
  out.includes('Read-only file system')
    ? fail('still EROFS: ' + out.slice(0, 120))
    : ok('no read-only error');
  out.startsWith('❌')
    ? fail('request failed: ' + out.split('\n')[0])
    : ok('attach succeeded (no ❌)');
  out.includes('#pull-35') || out.includes('"number": 35')
    ? ok('output holds the #35 record')
    : fail('output: ' + out.slice(0, 160));
  out.includes(keepProject)
    ? ok(`project preserved (${keepProject})`)
    : fail('project changed: ' + out.slice(0, 160));

  await browser.close();
  console.log(process.exitCode ? 'ATTACH WRITE TEST FAILED' : 'ALL ATTACH WRITE CHECKS PASSED');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
