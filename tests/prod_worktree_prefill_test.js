// Production proof for the worktree form prefill and the 🥾 Worktree button:
// the form fills itself from the paste's refs + the record store, and the
// click creates the worktree instead of 400ing on "needs name and branch".
//
//   NODE_PATH=<worktree>/node_modules node tests/prod_worktree_prefill_test.js <paste-id>
const puppeteer = require(process.env.PUPPETEER_PATH || 'puppeteer');

const paste = process.argv[2] || '20261115_161555_github_tile_check_hmupmk7qcv4w';
const base = 'https://solana.solfunmeme.com/pastebin';

const fail = (msg) => { console.error('  ❌ ' + msg); process.exitCode = 1; };
const ok = (msg) => console.log('  ✅ ' + msg);
const val = (page, sel) => page.$eval(sel, (el) => el.value);

(async () => {
  const browser = await puppeteer.launch({
    headless: 'new',
    args: ['--no-sandbox', '--host-resolver-rules=MAP solana.solfunmeme.com 127.0.0.1'],
  });
  const page = await browser.newPage();
  page.on('pageerror', (e) => console.log('  ⚠ pageerror: ' + e.message));

  await page.goto(`${base}/paste/${paste}`, { waitUntil: 'networkidle2', timeout: 60000 });

  // ── 1. offline derivation: name + branch filled from the paste's refs ───
  const wt = await val(page, `#gh-wt-${paste}`);
  const br = await val(page, `#gh-branch-${paste}`);
  wt === 'gh-pr-35' ? ok('worktree name derived (gh-pr-35)') : fail('worktree name: ' + JSON.stringify(wt));
  br === 'gh-pr-35' ? ok('branch derived (gh-pr-35)') : fail('branch: ' + JSON.stringify(br));

  // ── 2. record-store upgrade: the form matches the record, not defaults ──
  await page.waitForFunction(
    (id) => window.ghPrefillDone === id,
    { timeout: 15000 },
    paste
  );
  ok('state upgrade ran (ghPrefillDone)');
  const rec = await page.evaluate(async () => {
    const r = await fetch('/pastebin/gh-api/state').then((x) => x.json());
    const recs = (r.result && r.result.records) || [];
    return recs.find((x) => x.key === 'meta-introspector/kant-zk-pastebin#pull-35') || null;
  });
  rec ? ok('record for #35 found in state') : fail('no record for #35');
  const proj = await val(page, `#gh-proj-${paste}`);
  rec && proj === rec.project && proj !== 'global'
    ? ok(`project upgraded from the record store (${proj})`)
    : fail(`project: ${JSON.stringify(proj)} vs record ${rec && rec.project}`);
  const brRec = await val(page, `#gh-branch-${paste}`);
  rec && rec.branch && brRec === rec.branch
    ? ok(`branch matches the record (${brRec})`)
    : fail(`branch: ${JSON.stringify(brRec)} vs record ${rec && rec.branch}`);

  // ── 3. click 🥾 Worktree with the prefilled form ─────────────────────────
  const btn = await page.$(`button[onclick*="'worktree'"]`);
  btn ? ok('worktree button found') : fail('no worktree button');
  await btn.click();
  await page.waitForFunction(
    (id) => {
      const pre = document.getElementById('gh-out-' + id);
      return pre && pre.style.display === 'block' && !pre.textContent.startsWith('⌛');
    },
    { timeout: 90000 },
    paste
  );
  const out = await page.$eval(`#gh-out-${paste}`, (el) => el.textContent);

  // ── 4. the answer: a created worktree, not the old 400 ───────────────────
  out.includes('needs name and branch')
    ? fail('still 400 on empty fields')
    : ok('no name/branch 400');
  if (out.includes('already exists')) {
    // Re-run: the worktree from the previous pass is still there. The
    // validation gate passed either way, which is what the 400 was about.
    ok('worktree already exists — accepted as idempotent re-run');
  } else {
    out.startsWith('❌')
      ? fail('request failed: ' + out.split('\n')[0])
      : ok('worktree created (no ❌)');
    out.includes('worktree gh-pr-35 on gh-pr-35 at /mnt/data3/kant/gh-pr-35')
      ? ok('output names the worktree, branch and path')
      : fail('output: ' + out.slice(0, 200));
  }

  await browser.close();
  console.log(process.exitCode ? 'WORKTREE PREFILL TEST FAILED' : 'ALL WORKTREE PREFILL CHECKS PASSED');
})().catch((e) => {
  console.error(e);
  process.exit(1);
});
