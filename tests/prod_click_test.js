// Production proof through the public URL: the zone tile's live preview and
// the github tile's buttons, both resolving <base>/gh-api (nginx → zone →
// chroot → AppArmor → api.github.com).
//
//   NODE_PATH=<worktree>/node_modules node tests/prod_click_test.js <zone-paste-id> <github-paste-id>
//
// Chrome may pick the office LAN address for solana.solfunmeme.com (the hosts
// file answers 127.0.0.1 and 192.168.68.62) — the launch args pin the first.
const puppeteer = require(process.env.PUPPETEER_PATH || 'puppeteer');

const zonePaste = process.argv[2];
const ghPaste = process.argv[3];
const base = 'https://solana.solfunmeme.com/pastebin';

const fail = (msg) => { console.error('  ❌ ' + msg); process.exitCode = 1; };
const ok = (msg) => console.log('  ✅ ' + msg);

(async () => {
  const browser = await puppeteer.launch({
    headless: 'new',
    args: [
      '--no-sandbox',
      // The domain answers 127.0.0.1 (this box's nginx) and 192.168.68.62
      // (the office LAN address); curl takes the first, Chrome may not.
      '--host-resolver-rules=MAP solana.solfunmeme.com 127.0.0.1',
    ],
  });
  const page = await browser.newPage();
  page.on('pageerror', (e) => console.log('  ⚠ pageerror: ' + e.message));

  // ── 1. the 🐙 GitHub Zone status tile: live preview ─────────────────────
  await page.goto(`${base}/paste/${zonePaste}`, { waitUntil: 'networkidle2', timeout: 60000 });
  (await page.$('.ghzone-tile')) ? ok('zone tile rendered') : fail('no .ghzone-tile element');
  try {
    await page.waitForFunction(
      () => {
        const dot = document.querySelector('.ghzone-tile .gz-dot');
        return dot && dot.textContent === '●';
      },
      { timeout: 30000 }
    );
    ok('live preview connected (green dot) through <base>/gh-api');
  } catch (e) {
    const st = await page.evaluate(() => (document.querySelector('.ghzone-tile .gz-status') || {}).textContent);
    fail(`zone never went live; status: ${st}`);
  }
  const preview = await page.evaluate(() => ({
    count: (document.querySelector('.ghzone-tile .gz-count') || {}).textContent,
    text: (document.querySelector('.ghzone-tile .gz-preview') || {}).textContent,
    ver: (document.querySelector('.ghzone-tile .gz-ver') || {}).textContent,
  }));
  preview.count === '1' ? ok('record count = 1 (migrated PR #35 record)') : fail(`gz-count: ${preview.count}, want 1`);
  preview.text.includes('gh-pr-35') ? ok('preview shows the branch record') : fail(`preview text: ${preview.text}`);
  // The worktree field is compared against the live record rather than a
  // hard-coded path — the record follows whichever worktree was last cut.
  const rec = await page.evaluate(async () => {
    const r = await fetch('/pastebin/gh-api/state').then((x) => x.json());
    const recs = (r.result && r.result.records) || [];
    return recs.find((x) => x.branch === 'gh-pr-35') || null;
  });
  rec && rec.worktree && preview.text.includes(rec.worktree)
    ? ok(`preview shows the worktree record (${rec.worktree})`)
    : fail(`worktree missing from preview; record: ${rec && rec.worktree}`);
  preview.ver === 'live' ? ok('health reports live') : fail(`gz-ver: ${preview.ver}`);
  await page.screenshot({ path: '/tmp/opencode/zone-tile.png' });
  console.log('  📷 /tmp/opencode/zone-tile.png');

  // ── 2. the 🐙 GitHub tile: click Fetch through the full chain ───────────
  await page.goto(`${base}/paste/${ghPaste}`, { waitUntil: 'networkidle2', timeout: 60000 });
  (await page.$('.github-tile')) ? ok('github tile rendered') : fail('no .github-tile element');
  const installed = await page.evaluate(() => typeof window.ghTile === 'function');
  installed ? ok('tile script installed') : fail('tile script did not install');
  await page.evaluate(() => {
    const btn = [...document.querySelectorAll('.github-tile button')].find((b) => b.textContent.includes('🔍 Fetch'));
    btn.click();
  });
  try {
    await page.waitForFunction(
      () => /"kind":\s*"pull"/.test((document.querySelector('[id^="gh-out-"]') || {}).textContent || ''),
      { timeout: 60000 }
    );
    ok('Fetch returned the PR from api.github.com through nginx → zone → chroot → AppArmor');
  } catch (e) {
    const out = await page.evaluate(() => (document.querySelector('[id^="gh-out-"]') || {}).textContent);
    fail(`Fetch output missing; got: ${String(out).slice(0, 300)}`);
  }
  const fetchOut = await page.evaluate(() => document.querySelector('[id^="gh-out-"]').textContent);
  fetchOut.includes('audit/int44-safe-url') ? ok('head branch shown') : fail('head branch not in output');
  fetchOut.includes('INT44') ? ok('PR title shown') : fail('PR title not in output');

  // ── 3. State through the same chain ─────────────────────────────────────
  await page.evaluate(() => {
    const btn = [...document.querySelectorAll('.github-tile button')].find((b) => b.textContent.includes('📄 State'));
    btn.click();
  });
  try {
    await page.waitForFunction(
      () => (document.querySelector('[id^="gh-out-"]') || {}).textContent?.includes('#pull-35'),
      { timeout: 30000 }
    );
    ok('State shows the migrated records');
  } catch (e) {
    const out = await page.evaluate(() => (document.querySelector('[id^="gh-out-"]') || {}).textContent);
    fail(`State output missing; got: ${String(out).slice(0, 300)}`);
  }
  await page.screenshot({ path: '/tmp/opencode/github-tile-prod.png' });
  console.log('  📷 /tmp/opencode/github-tile-prod.png');

  await browser.close();
  console.log(process.exitCode ? '❌ production click test FAILED' : '✅ production click test PASSED');
})();
