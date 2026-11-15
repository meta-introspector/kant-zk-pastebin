// Production proof for the 📋 Copy button on the Code-links tile: seed the
// hidden log <pre>, click Copy through the public URL, and read the clipboard
// back — then check the empty-log path flashes “no log yet”.
//
//   NODE_PATH=<worktree>/node_modules node tests/prod_copy_logs_test.js <paste-id>
//
// Chrome may pick the office LAN address for solana.solfunmeme.com (the hosts
// file answers 127.0.0.1 and 192.168.68.62) — the launch args pin the first.
const puppeteer = require(process.env.PUPPETEER_PATH || 'puppeteer');

const paste = process.argv[2] || '20261115_161555_github_tile_check_hmupmk7qcv4w';
const base = 'https://solana.solfunmeme.com/pastebin';
const btnSel = `#links-copy-${paste}`;

const fail = (msg) => { console.error('  ❌ ' + msg); process.exitCode = 1; };
const ok = (msg) => console.log('  ✅ ' + msg);

(async () => {
  const browser = await puppeteer.launch({
    headless: 'new',
    args: [
      '--no-sandbox',
      '--host-resolver-rules=MAP solana.solfunmeme.com 127.0.0.1',
    ],
  });
  const ctx = browser.defaultBrowserContext();
  await ctx.overridePermissions('https://solana.solfunmeme.com', [
    'clipboard-read',
    'clipboard-write',
  ]);
  const page = await browser.newPage();
  page.on('pageerror', (e) => console.log('  ⚠ pageerror: ' + e.message));

  await page.goto(`${base}/paste/${paste}`, { waitUntil: 'networkidle2', timeout: 60000 });

  // ── 1. the button exists next to 📜 Log ─────────────────────────────────
  (await page.$(btnSel)) ? ok('copy button rendered') : fail('no ' + btnSel);

  // ── 2. copy a seeded log: flash + clipboard contents ────────────────────
  await page.evaluate((id) => {
    const pre = document.getElementById('links-log-' + id);
    pre.textContent = 'recipe · command · exit 0\n\nseeded log line for the copy test';
  }, paste);
  await page.click(btnSel);
  await new Promise((r) => setTimeout(r, 400));
  const label = await page.$eval(btnSel, (b) => b.textContent);
  label.includes('✓ Copied') ? ok('button flashed ✓ Copied') : fail('label: ' + label);
  const clip = await page.evaluate(() => navigator.clipboard.readText());
  clip.includes('seeded log line')
    ? ok('clipboard holds the log text')
    : fail('clipboard: ' + JSON.stringify(String(clip).slice(0, 80)));

  // ── 3. the log <pre> is revealed by the copy ────────────────────────────
  const shown = await page.$eval(`#links-log-${paste}`, (el) => el.style.display);
  shown === 'block' ? ok('log panel revealed') : fail('log display: ' + shown);

  // ── 4. empty log → “no log yet” flash, no clipboard write ───────────────
  await page.evaluate((id) => {
    document.getElementById('links-log-' + id).textContent = '';
  }, paste);
  await page.click(btnSel);
  await new Promise((r) => setTimeout(r, 300));
  const label2 = await page.$eval(btnSel, (b) => b.textContent);
  label2.includes('no log yet')
    ? ok('empty log → “no log yet” flash')
    : fail('label after empty copy: ' + label2);

  await browser.close();
  console.log(process.exitCode ? 'COPY-LOGS TEST FAILED' : 'ALL COPY-LOGS CHECKS PASSED');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
