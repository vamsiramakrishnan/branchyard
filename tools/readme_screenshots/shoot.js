// Takes the README screenshots for tools/readme_screenshots/generate.py, which runs the server
// and plays the demo first. It only opens pages and clicks what a person would; it never changes
// the page.
//
// PLAYWRIGHT names the playwright module; BY_URL the server; BY_TOKEN the server token the demo
// ran as, which the connect form takes, so the browser is a member of the workspace the demo
// made; BY_PLAN what to open and the reply text each view must show; BY_FORBIDDEN text no page
// may contain anywhere, its paths and token among them; BY_OUT the directory for the PNGs.
'use strict';

const path = require('path');
const { chromium } = require(process.env.PLAYWRIGHT);

const plan = JSON.parse(process.env.BY_PLAN);
const forbidden = JSON.parse(process.env.BY_FORBIDDEN);
const app = `${process.env.BY_URL}/app/`;
const TURN = { timeout: 60000 };

async function signIn(browser, options) {
  const context = await browser.newContext({ colorScheme: 'light', reducedMotion: 'reduce', ...options });
  const page = await context.newPage();
  const problems = [];
  page.on('pageerror', (e) => problems.push(String(e)));
  page.on('console', (m) => { if (m.type() === 'error') problems.push(m.text()); });
  await page.goto(app);
  await page.getByLabel('Server token', { exact: true }).fill(process.env.BY_TOKEN);
  await page.getByRole('button', { name: 'Connect to server', exact: true }).click();
  await page.locator('#branch-list a.branch-row').first().waitFor(TURN);
  return { page, problems };
}

async function shoot(page, problems, file, schemes) {
  await page.mouse.move(0, 0);
  await page.waitForFunction(() => !document.querySelector('.toast'), null, { timeout: 15000 });
  if (problems.length) throw new Error(`the page reported: ${problems.join('; ')}`);
  const text = await page.evaluate(() => document.body.innerText);
  const leaked = forbidden.filter((secret) => text.includes(secret));
  if (leaked.length) throw new Error(`${file} would show ${leaked.length} forbidden string(s)`);
  for (const scheme of schemes) {
    await page.emulateMedia({ colorScheme: scheme });
    const name = scheme === 'dark' ? `${file}-dark.png` : `${file}.png`;
    await page.screenshot({ path: path.join(process.env.BY_OUT, name), animations: 'disabled' });
    process.stdout.write(`${name}\n`);
  }
  await page.emulateMedia({ colorScheme: 'light' });
}

async function openBranch(page) {
  await page.locator('header#strip').getByRole('button', { name: 'Merge', exact: true }).waitFor(TURN);
  await page.locator('#convo .turn .agent', { hasText: plan.branchSays }).waitFor(TURN);
  await page.locator('#changes pre.diff').waitFor(TURN);
}

(async () => {
  const browser = await chromium.launch({ args: ['--no-sandbox'] });
  try {
    const desktop = await signIn(browser, { viewport: { width: 1440, height: 900 } });
    let page = desktop.page;
    // Home is the board: the yard's numbers, then every open branch on one clock, its turns and
    // calls drawn where they happened, the parked branch's wait filled amber; the day's decisions
    // and the spend under it. Each row's track is read from its timeline, so wait for all of them:
    // a row says `data-track="loaded"` once it is drawn from it.
    await page.goto(`${app}#/`);
    await page.waitForFunction(() => {
      const rows = Array.from(document.querySelectorAll('#main .board-row[data-branch]'));
      return rows.length > 0 && rows.every((row) => row.dataset.track === 'loaded');
    }, null, TURN);
    await page.locator(`#main .board-row.board-parked[data-branch="${plan.parked}"] .rail .wait`).waitFor(TURN);
    await page.locator('#main .board-row.board-running .rail .call').first().waitFor(TURN);
    await page.locator('#main .board-row.board-ready .rail .rail-ready').first().waitFor(TURN);
    await page.locator('#main .home-lower .recent li').first().waitFor(TURN);
    await shoot(page, desktop.problems, 'console-board', ['light', 'dark']);

    // Needs you is a deck: the parked branch's ask first, the ready branches queued in the bay.
    await page.goto(`${app}#/attention`);
    await page.locator('#main .deck-card.deck-approval').waitFor(TURN);
    await page.locator('#main .bay-item').first().waitFor(TURN);
    await page.locator('#main .recent-box .recent li').first().waitFor(TURN);
    // The card's evidence is read after the card is drawn: wait for what the agent was doing.
    await page.locator('#main .deck-card .deck-section .rich').first().waitFor(TURN);
    await shoot(page, desktop.problems, 'console-decide', ['light', 'dark']);

    await page.goto(`${app}#/b/${plan.repo}/${plan.branch}`);
    await openBranch(page);
    await page.locator('#convo .turn .notes .note').first().waitFor();
    await shoot(page, desktop.problems, 'console-branches', ['light', 'dark']);

    // Changes reviews the branch's candidate file by file and collects inline line comments.
    await page.goto(`${app}#/changes/${plan.repo}/${plan.branch}`);
    await page.locator('.ch-host[data-ready="true"]').waitFor(TURN);
    await page.locator('.ch-viewed[data-path="tests/parser.rs"]').check();
    await page.locator('.ch-file[data-path="src/record.rs"]').click();
    const gutter = (n) => page.locator(`tr.ch-line[data-side="new"][data-line="${n}"] button.ch-gutter`);
    await gutter(6).click();
    await page.locator('.ch-composer').waitFor(TURN);
    await page.locator('.ch-input').fill('Keep Vec private so callers rely on insert() order.');
    await page.getByRole('button', { name: 'Add to review' }).click();
    await page.locator('.ch-pending').first().waitFor(TURN);
    const from = await gutter(10).boundingBox();
    const to = await gutter(12).boundingBox();
    await page.mouse.move(from.x + from.width / 2, from.y + from.height / 2);
    await page.mouse.down();
    await page.mouse.move(to.x + to.width / 2, to.y + to.height / 2, { steps: 4 });
    await page.mouse.up();
    await page.locator('.ch-composer').waitFor(TURN);
    await page.locator('.ch-input').fill('Document linear scan cost for repeated keys.');
    const composerBox = await page.locator('.ch-composer').boundingBox();
    if (!composerBox || composerBox.y + composerBox.height > 896) {
      throw new Error(`console-changes composer clipped at y=${composerBox && composerBox.y + composerBox.height}`);
    }
    await shoot(page, desktop.problems, 'console-changes', ['light', 'dark']);

    // Trajectory draws the turn waterfall and opens a step's events lazily on click.
    await page.goto(`${app}#/trajectory/${plan.repo}/${plan.branch}`);
    await page.locator('.tj-host[data-ready="true"]').waitFor(TURN);
    const firstTool = page.locator(`.tj-turn[data-lane="${plan.branch}"] [data-kind="tool"]`).first();
    await firstTool.waitFor(TURN);
    await firstTool.click();
    await page.locator('.tj-detail[data-step] .tj-events li').first().waitFor(TURN);
    await shoot(page, desktop.problems, 'console-trajectory', ['light', 'dark']);

    // Settings > Tools puts connectors, skills and helpers in one table with Allowed and Mine controls.
    await page.goto(`${app}#/settings/tools`);
    await page.locator('#tools-table').waitFor(TURN);
    await page.locator('#tools-table tr[id^="tool-skill-"]').first().waitFor(TURN);
    await shoot(page, desktop.problems, 'console-tools', ['light', 'dark']);

    await page.goto(`${app}#/w/${plan.workspace}/s/${plan.session}`);
    await page.locator(`nav#sessions a.session-tab[data-session="${plan.session}"][aria-current="page"]`).waitFor(TURN);
    await page.locator('#convo .turn .agent', { hasText: plan.sessionSays }).waitFor(TURN);
    await page.locator('#tab-outputs').click();
    await page.locator(`#outputs-list li[data-artifact="${plan.output}"] button[data-preview="output:${plan.output}"]`).click();
    await page.locator('#preview-host .by-artifact-preview table td').first().waitFor(TURN);
    await shoot(page, desktop.problems, 'console-workspace', ['light', 'dark']);

    const phone = await signIn(browser, { viewport: { width: 390, height: 844 }, deviceScaleFactor: 2, isMobile: true, hasTouch: true });
    page = phone.page;
    await page.locator('#branch-list a.branch-row', { hasText: plan.branch }).click();
    await openBranch(page);
    await shoot(page, phone.problems, 'console-phone', ['light']);
  } finally {
    await browser.close();
  }
})().catch((e) => {
  process.stderr.write(`${e.stack || e}\n`);
  process.exit(1);
});
