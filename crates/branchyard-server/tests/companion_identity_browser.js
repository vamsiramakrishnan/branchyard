// An operator can see two repositories. Change the selected repository
// and then the signed-in account during Undo. Watch every attempted
// approval, including one the server would reject. Only the final
// deliberate answer should reach the waiting fake agent.
'use strict';

const { chromium } = require(process.env.PLAYWRIGHT);

async function checkHeldAnswers(browser) {
  const tab = await browser.newPage({ serviceWorkers: 'block' });
  const writes = [];
  const errors = [];
  tab.on('pageerror', (e) => errors.push(String(e)));
  tab.on('request', (r) => {
    if (r.method() === 'POST' && /\/approvals\//.test(r.url())) writes.push(new URL(r.url()).pathname);
  });
  const submit = async () => {
    await tab.getByLabel('Server token', { exact: true }).fill(process.env.BY_REVIEW_TOKEN);
    await tab.getByRole('button', { name: 'Connect to server' }).click();
  };
  const go = (hash) => tab.evaluate((h) => { location.hash = h; }, hash);
  const hold = async (key, action) => {
    await go('#/attention');
    const card = tab.locator('#main .deck-card.deck-approval', { hasText: 'asker wants to' });
    await card.waitFor();
    await tab.clock.pauseAt(new Date((await tab.evaluate(() => Date.now())) + 60000));
    await card.focus();
    await tab.keyboard.press(key);
    await tab.locator('.bay-held', { hasText: `asker: ${action}` }).waitFor();
  };
  const check = async (step) => {
    await tab.clock.fastForward(10000);
    await tab.clock.resume();
    // A round trip orders the assertion after any fetch the clock fired.
    await tab.evaluate(async () => { await fetch('/app/', { cache: 'no-store' }); });
    if (writes.length) throw new Error(`${step} sent a previous approval to ${writes.join(', ')}`);
    if (errors.length) throw new Error(`${step} raised ${errors.join(', ')}`);
  };

  await tab.clock.install({ time: new Date(Date.now() - 60000) });
  await tab.goto(`${process.env.BY_URL}/app/`);
  await submit();
  await tab.locator('#sidebar').waitFor();
  await hold('Enter', 'allowing');
  await tab.locator('#repo').selectOption('repo:docs');
  await tab.getByText('No branches yet.').waitFor();
  await check('switching repository');

  await tab.locator('#repo').selectOption('repo:app');
  await tab.locator('#lane-needs a', { hasText: 'asker' }).waitFor();
  await hold('n', 'denying');
  // The old account's push settings and an unfinished manual login can
  // both return authentication errors after a new pairing succeeds.
  let release;
  const held = new Promise((resolve) => { release = resolve; });
  const failure = { error: { code: 'unauthorized', message: 'Previous login failed' } };
  const delay = async (endpoint, status, action, json = failure) => {
    const request = tab.waitForRequest(endpoint);
    await tab.route(endpoint, async (route) => {
      await held;
      await route.fulfill({ status, json });
    }, { times: 1 });
    await action();
    return request;
  };
  const push = await delay('**/v1/app/push', 401, () => go('#/settings'));
  await tab.getByRole('button', { name: 'Sign out', exact: true }).click();
  await tab.getByRole('heading', { name: 'Connect to Branchyard' }).waitFor();
  const login = await delay('**/v1/app/me', 403, submit);
  // One older link is still loading its repositories. Two others have
  // outstanding pairing responses. Only the final link is a real exchange.
  const prior = { token: process.env.BY_REVIEW_TOKEN, me: { name: 'fixture' } };
  await tab.route('**/app/pair', (route) => route.fulfill({ json: prior }), { times: 1 });
  const repos = await delay('**/v1/repos', 403, () => go('#pair=loading'));
  const success = await delay('**/app/pair', 200, () => go('#pair=older'), prior);
  const refused = await delay('**/app/pair', 401, () => go('#pair=refused'));
  await go(`#pair=${process.env.BY_CODE}`);
  await tab.locator('#sidebar').waitFor();
  release();
  await Promise.all([push, login, repos, success, refused].map(async (request) => {
    const response = await request.response();
    if (!response || await response.finished()) throw new Error('a delayed response never reached the browser');
  }));
  await check('changing operator');
  if (await tab.locator('#sidebar').isHidden() || await tab.getByLabel('Server token', { exact: true }).count()) {
    throw new Error('an old login error replaced the current operator');
  }
  if (await tab.evaluate((prior) => sessionStorage.getItem('branchyard.token') === prior, prior.token)) {
    throw new Error('an obsolete link replaced the latest pairing');
  }

  // The new operator must be able to decide the original approval, once.
  await hold('Enter', 'allowing');
  await tab.clock.fastForward(10000);
  await tab.clock.resume();
  await tab.locator('#lane-ready a', { hasText: 'asker' }).waitFor();
  if (writes.length !== 1 || !writes[0].startsWith('/v1/repos/app/approvals/') || !writes[0].endsWith('/allow')) {
    throw new Error(`expected one allow in app, saw ${writes.join(', ')}`);
  }
  if (errors.length) throw new Error(errors.join(', '));
}

(async () => {
  const browser = await chromium.launch();
  try {
    await checkHeldAnswers(browser);
  } finally {
    await browser.close();
  }
})().catch((error) => {
  process.stderr.write(`${error.stack || error}\n`);
  process.exitCode = 1;
});
