const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../../ui/arrange.js'), 'utf8');

for (const outcome of ['confirmed', 'timed out', 'offline']) {
  test('remote Arrange readback ' + outcome, async () => {
    const displays = [
      {id:1, displayId:1, host:'remote', primary:true, gx:100, gy:0, savedX:100, savedY:0, localX:0, localY:0},
      {id:2, displayId:2, host:'remote', gx:100, gy:100, savedX:200, savedY:0, localX:100, localY:0}
    ];
    const host = {id:'remote', locked:false, savedLock:false, online:outcome!=='offline', displays};
    let now = 0;
    const errors = [];
    const ctx = vm.createContext({
      snapshot:{space:{code:'test'},local:{id:'local'},layout:{version:3,hostLocks:{}}},
      hosts:new Map([[host.id, host]]), hostOf:()=>host, allDisplays:()=>displays,
      applying:false, drag:null, invoke:async()=>17, refresh:async()=>{},
      performance:{now:()=>now},
      setTimeout(resolve, ms) {
        now += ms;
        if (outcome==='confirmed') Object.assign(displays[1], {localX:0,localY:100});
        resolve();
      },
      errors
    });
    vm.runInContext(source, ctx);
    vm.runInContext(`
      updateButtons=renderSelection=renderCanvas=refit=()=>{};
      layoutError=e=>{ errors.push(e); layoutErrors.set(e.hostId,e); };
    `, ctx);
    await vm.runInContext('apply()', ctx);
    if (outcome==='timed out') {
      assert.deepEqual(JSON.parse(JSON.stringify(errors)), [
        {hostId:'remote',layoutVersion:17,message:'Timed out'}
      ]);
      assert.equal(now, 10000);
      assert.equal(vm.runInContext('isDirty()', ctx), true);
    } else {
      assert.equal(errors.length, 0);
      assert.equal(now, outcome==='offline' ? 0 : 100);
    }
    assert.equal(ctx.applying, false);
  });
}

for (const early of [true, false]) {
  test('restore rejected draft when profile history skips revisions, error ' +
    (early ? 'before' : 'after') + ' command reply', async () => {
    const d = {host:'peer', id:1, displayId:1, w:100, h:100, gx:42, gy:0, savedX:0, savedY:0};
    const host = {id:'peer', name:'Mac', online:true, locked:false, savedLock:false, displays:[d]};
    const reject = () => vm.runInContext(
      "layoutError({hostId:'peer',layoutVersion:17,message:'OS rejected arrangement'})", ctx);
    const ctx = vm.createContext({
      snapshot:{space:{code:'test'},local:{id:'local'},layout:{version:3,hostLocks:{peer:false}}},
      hosts:new Map([[host.id,host]]), hostOf:()=>host, allDisplays:()=>[d],
      applying:false, drag:null, performance:{now:()=>0}, rememberError:()=>{}, toast:()=>{},
      invoke:async(name,args)=>{
        assert.equal(name,'apply_layout');
        assert.equal(args.returnVersion,true);
        d.gx=d.savedX; // Corrected OS readback replaced the optimistic position.
        if (early) reject();
        return 17;
      },
      refresh:async()=>{ if (!early) reject(); }
    });
    vm.runInContext(source, ctx);
    vm.runInContext('updateButtons=renderSelection=renderCanvas=refit=()=>{}',ctx);
    await vm.runInContext('apply()',ctx);
    assert.equal(d.gx,42);
    assert.equal(vm.runInContext("layoutErrors.get('peer').version",ctx),17);
  });
}
