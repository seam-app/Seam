// Run against the checkout, or pass alternating app.js paths and "current" for paired runs.
// SEAM_CHROMIUM_CHANNEL=msedge selects installed Edge through Playwright.
const assert = require('node:assert/strict');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const {chromium} = require('playwright');
const fixture = require('../app/src-tauri/src/mock-space.json');

async function measure(browser, appScript) {
  const page = await browser.newPage();
  const errors = [];
  page.on('pageerror', err => errors.push(err.message));
  if (appScript) await page.route('**/app.js', route => route.fulfill({path:appScript, contentType:'text/javascript'}));
  await page.addInitScript(data => {
    let ticks = 0, requests = 0, pushes = 0, hidden = false, hold = false, release;
    const listeners = {};
    const peer = data.peers.find(host => host.id !== data.local.id);
    for (const host of data.peers) host.online = host.id === data.local.id;
    const interval = window.setInterval.bind(window);
    window.setInterval = (callback, delay, ...args) => interval(() => {
      if (delay === 1000) ticks++;
      callback(...args);
    }, delay);
    Object.defineProperty(document, 'hidden', {get:() => hidden});
    window.__TAURI__ = {
      window:{getCurrentWindow:()=>({})},
      core:{invoke:async name => {
        if (name === 'get_snapshot') {
          requests++;
          const copy = structuredClone(data);
          if (hold) {
            hold = false;
            await new Promise(resolve => { release = resolve; });
          }
          return copy;
        }
      }},
      event:{listen:async (name, callback) => { listeners[name] = callback; }}
    };
    window.probe = {
      counters:() => [ticks,requests,pushes],
      holdNext:() => { hold = true; },
      pending:() => Boolean(release),
      release:() => { release(); release = undefined; },
      connect:online => {
        peer.online = online;
        data.activeHost = online ? peer.id : data.local.id;
        pushes++;
        listeners.snapshot({payload:structuredClone(data)});
      },
      hide:value => {
        hidden = value;
        document.dispatchEvent(new Event('visibilitychange'));
      }
    };
  }, fixture);
  try {
    await page.goto(pathToFileURL(path.resolve(__dirname,'../ui/index.html')).href);
    await page.waitForFunction(() => typeof snapshot !== 'undefined' && snapshot && window.probe.counters()[1] > 0);
    const results = {};
    async function phase(name) {
      const before = await page.evaluate(() => probe.counters());
      await page.waitForTimeout(3100);
      const after = await page.evaluate(() => probe.counters());
      results[name] = after.map((value,i) => value-before[i]);
    }
    await phase('noPeer');
    await page.evaluate(() => probe.connect(true));
    assert.equal(await page.evaluate(() => snapshot.activeHost !== snapshot.local.id),true);
    await phase('connected');
    await page.evaluate(() => probe.hide(true));
    await phase('hidden');
    const beforeFocus = await page.evaluate(() => probe.counters()[1]);
    await page.evaluate(() => {
      probe.hide(false);
      window.dispatchEvent(new Event('focus'));
    });
    assert.equal(await page.evaluate(() => probe.counters()[1]),beforeFocus+1);
    await phase('shown');
    await page.evaluate(() => probe.connect(false));
    assert.equal(await page.evaluate(() => snapshot.activeHost === snapshot.local.id),true);
    await phase('disconnected');
    await page.evaluate(() => probe.connect(true));
    await phase('reconnected');
    assert.equal(await page.evaluate(() => snapshot.activeHost !== snapshot.local.id),true);
    await page.evaluate(() => {
      probe.connect(true);
      window.pushTimer = setInterval(() => probe.connect(true), 250);
    });
    await phase('pushing');
    assert.equal(results.pushing[1],0,'fresh push events should satisfy link sampling');
    await page.evaluate(() => { clearInterval(window.pushTimer); probe.holdNext(); });
    await page.waitForFunction(() => probe.pending());
    await page.evaluate(() => { probe.connect(false); probe.release(); });
    await phase('lateReply');
    assert.equal(await page.evaluate(() => snapshot.activeHost === snapshot.local.id),true);
    for (const state of ['noPeer','hidden','disconnected','lateReply']) {
      assert.equal(results[state][1],0, state+' requested a snapshot');
      if (!appScript) assert.equal(results[state][0],0, state+' woke the poll timer');
    }
    for (const state of ['connected','shown','reconnected']) {
      assert.ok(results[state][1] > 0, state+' missed link sampling');
    }
    assert.deepEqual(errors,[]);
    return results;
  } finally { await page.close(); }
}

async function main() {
  const browser = await chromium.launch({channel:process.env.SEAM_CHROMIUM_CHANNEL});
  const variants = process.argv.slice(2);
  try {
    for (const source of variants.length ? variants : ['current']) {
      const results = await measure(browser,source === 'current' ? undefined : path.resolve(source));
      console.log(JSON.stringify({source,windowMs:3100,counts:['timerCallbacks','snapshotRequests','pushesDuringWindow'],results}));
    }
  } finally { await browser.close(); }
}
main().catch(error => { console.error(error); process.exitCode=1; });
