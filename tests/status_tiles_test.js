// Production proof for the status tiles: the 🛡️ SELinux policy store tile on
// a policy paste and the 🧬 zkperf pipeline tile on a bench paste, both
// resolving <base>/gh-api (nginx → zone → chroot). The selinux data comes
// from a root-side snapshot (semodule -l is root-only; the API is mdupont);
// the zkperf data comes from the read-only /mnt/data1 bind, and the tile's
// verify button runs zkperf-audit verify through the same chain.
//
//   NODE_PATH=<worktree>/node_modules node tests/status_tiles_test.js <selinux-paste-id> <zkperf-paste-id>
//
// Chrome may pick the office LAN address for solana.solfunmeme.com (the hosts
// file answers 127.0.0.1 and 192.168.68.62) — the launch args pin the first.
const puppeteer = require(process.env.PUPPETEER_PATH || 'puppeteer');

const selinuxPaste = process.argv[2];
const zkperfPaste = process.argv[3];
const base = 'https://solana.solfunmeme.com/pastebin';

const fail = (msg) => { console.error('  ❌ ' + msg); process.exitCode = 1; };
const ok = (msg) => console.log('  ✅ ' + msg);

(async () => {
  if (!selinuxPaste || !zkperfPaste) {
    console.error('usage: status_tiles_test.js <selinux-paste-id> <zkperf-paste-id>');
    process.exit(2);
  }
  const browser = await puppeteer.launch({
    headless: 'new',
    args: [
      '--no-sandbox',
      '--host-resolver-rules=MAP solana.solfunmeme.com 127.0.0.1',
    ],
  });
  const page = await browser.newPage();
  page.on('pageerror', (e) => console.log('  ⚠ pageerror: ' + e.message));

  // ── 1. the 🛡️ SELinux policy store tile ─────────────────────────────────
  await page.goto(`${base}/paste/${selinuxPaste}`, { waitUntil: 'networkidle2', timeout: 60000 });
  (await page.$('.selinux-tile')) ? ok('selinux tile rendered') : fail('no .selinux-tile element');
  try {
    await page.waitForFunction(
      () => {
        const dot = document.querySelector('.selinux-tile .ss-dot');
        return dot && dot.textContent === '●';
      },
      { timeout: 30000 }
    );
    ok('snapshot live (green dot) through <base>/gh-api');
  } catch (e) {
    const st = await page.evaluate(() => (document.querySelector('.selinux-tile .ss-status') || {}).textContent);
    fail(`selinux tile never went live; status: ${st}`);
  }
  const ss = await page.evaluate(() => ({
    count: (document.querySelector('.selinux-tile .ss-count') || {}).textContent,
    chips: (document.querySelector('.selinux-tile .ss-chips') || {}).textContent,
    enf: (document.querySelector('.selinux-tile .ss-enf') || {}).textContent,
    pol: (document.querySelector('.selinux-tile .ss-pol') || {}).textContent,
  }));
  // The store's own size — assert "large policy", not an exact count, so a
  // future policy update doesn't turn this test red for no reason.
  parseInt(ss.count, 10) >= 100
    ? ok(`module count = ${ss.count}`)
    : fail(`module count: ${ss.count}, want >= 100`);
  for (const m of ['gh_zone', 'github_actions_api_bench', 'kagenti_agents']) {
    ss.chips.includes(m) ? ok(`house module chip: ${m}`) : fail(`chip missing: ${m} (chips: ${ss.chips})`);
  }
  /(enforcing|permissive|disabled)/.test(ss.enf)
    ? ok(`enforcement: ${ss.enf}`)
    : fail(`enforcement text: ${ss.enf}`);
  ss.pol && ss.pol !== '?' ? ok(`policy: ${ss.pol}`) : fail(`policy: ${ss.pol}`);
  await page.screenshot({ path: '/tmp/opencode/selinux-tile.png' });
  console.log('  📷 /tmp/opencode/selinux-tile.png');

  // ── 2. the 🧬 zkperf pipeline tile ──────────────────────────────────────
  await page.goto(`${base}/paste/${zkperfPaste}`, { waitUntil: 'networkidle2', timeout: 60000 });
  (await page.$('.zkperf-tile')) ? ok('zkperf tile rendered') : fail('no .zkperf-tile element');
  try {
    // every phase marked ✓ (no ○ left in the phase strip)
    await page.waitForFunction(
      () => {
        const s = document.querySelector('.zkperf-tile .zk-phases');
        return s && s.textContent.includes('chain') && !s.textContent.includes('○');
      },
      { timeout: 30000 }
    );
    ok('all five pipeline phases present (record → generate → lean → semodule → chain)');
  } catch (e) {
    const ph = await page.evaluate(() => (document.querySelector('.zkperf-tile .zk-phases') || {}).textContent);
    fail(`phases incomplete; got: ${ph}`);
  }
  const zk = await page.evaluate(() => ({
    dir: (document.querySelector('.zkperf-tile .zk-dir') || {}).textContent,
    shards: (document.querySelector('.zkperf-tile .zk-shards') || {}).textContent,
    commit: (document.querySelector('.zkperf-tile .zk-commit') || {}).textContent,
  }));
  String(zk.dir).includes('bench-github-actions-api')
    ? ok(`bench dir: ${zk.dir}`)
    : fail(`zk-dir: ${zk.dir}`);
  zk.shards === '4' ? ok('4 audit shards') : fail(`shards: ${zk.shards}, want 4`);
  zk.commit === 'f51d93c691ce7fed'
    ? ok('last recorded commitment shown')
    : fail(`commitment: ${zk.commit}`);

  // ── 3. the verify button: zkperf-audit through the same chain ───────────
  await page.evaluate(() => document.querySelector('.zkperf-tile .zk-verify').click());
  try {
    await page.waitForFunction(
      () => ((document.querySelector('.zkperf-tile .zk-out') || {}).textContent || '').includes('COMPLIANT'),
      { timeout: 60000 }
    );
    ok('verify → ✓ COMPLIANT through <base>/gh-api → zone → chroot → /mnt/data1');
  } catch (e) {
    const out = await page.evaluate(() => (document.querySelector('.zkperf-tile .zk-out') || {}).textContent);
    fail(`verify output missing; got: ${String(out).slice(0, 300)}`);
  }
  const out = await page.evaluate(() => document.querySelector('.zkperf-tile .zk-out').textContent);
  out.includes('ecb4e54c40ae1070')
    ? ok('chain root shown (ecb4e54c40ae1070)')
    : fail(`root missing from verify output: ${out}`);

  await page.screenshot({ path: '/tmp/opencode/status-tiles.png' });
  console.log('  📷 /tmp/opencode/status-tiles.png');

  await browser.close();
  console.log(process.exitCode ? '❌ status tiles test FAILED' : '✅ status tiles test PASSED');
})();
