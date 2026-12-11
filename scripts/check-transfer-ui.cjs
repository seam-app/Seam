// Run with Playwright Chromium installed. SEAM_CHROMIUM_CHANNEL can select system Edge.
const assert = require('node:assert/strict');
const path = require('node:path');
const {pathToFileURL} = require('node:url');
const {chromium} = require('playwright');
const fixture = require('../app/src-tauri/src/mock-space.json');

async function check() {
  const browser = await chromium.launch({channel:process.env.SEAM_CHROMIUM_CHANNEL});
  try {
    for (const width of [720, 960, 1080, 1280]) {
      const page = await browser.newPage({viewport:{width,height:480}});
      const errors = [];
      page.on('pageerror', error => errors.push(error.message));
      await page.addInitScript(snapshot => {
        snapshot.arrangementNotice = 'automatic';
        snapshot.transfers = Array.from({length:14}, (_,i) => ({
          id:'out-'+i, direction:'out', name:'Long transfer name '+i+'.bin', bytes:2048, total:16384,
          state:({10:'offered', 11:'sourceOffline', 12:'queued', 13:'cancelled'})[i] || 'active'
        }));
        window.cancellations = [];
        window.__TAURI__ = {
          window:{getCurrentWindow:()=>({})}, event:{listen:async()=>{}},
          core:{invoke:async(name,args)=>{
            if (name==='get_snapshot') return snapshot;
            if (name==='cancel_transfer') {
              window.cancellations.push(args.id);
              for (const row of snapshot.transfers) {
                if (args.id===null || args.id===row.id) row.state='cancelled';
              }
            }
          }}
        };
      }, fixture);
      await page.goto(pathToFileURL(path.resolve(__dirname,'../ui/index.html')).href);
      const rows = page.locator('#xfers li');
      await rows.first().waitFor();
      assert.equal(await rows.count(),14);
      assert.equal(await rows.last().locator('button').isHidden(),true);
      const offered = page.locator('#xfers [data-id="out-10"]');
      assert.equal(await offered.locator('.meta').textContent(),'Waiting for paste');
      assert.equal(await offered.locator('button').isVisible(),true);
      assert.equal(await offered.locator('.bar').isHidden(),true);
      const offline = page.locator('#xfers [data-id="out-11"]');
      assert.equal(await offline.locator('.meta').textContent(),'Source offline');
      assert.equal(await offline.locator('button').isHidden(),true);
      assert.equal(await page.locator('#arrangement-note').isVisible(),true);
      const bounds = await rows.first().evaluate(row => {
        const bar=row.querySelector('.bar').getBoundingClientRect();
        const cancel=row.querySelector('button').getBoundingClientRect();
        return {progressTop:bar.top, cancelBottom:cancel.bottom, scroll:row.parentNode.scrollHeight};
      });
      assert.ok(bounds.progressTop >= bounds.cancelBottom,'progress bar overlaps Cancel');
      assert.ok(bounds.scroll > 164,'all transfers must be reachable by scrolling');
      await rows.first().locator('button').click();
      await page.locator('#cancel-transfers').click();
      await page.locator('#cancel-transfers').waitFor({state:'hidden'});
      assert.deepEqual(await page.evaluate(()=>window.cancellations),['out-0',null]);
      assert.deepEqual(errors,[]);
      await page.close();
    }
  } finally { await browser.close(); }
}

check().catch(error => { console.error(error); process.exitCode=1; });
