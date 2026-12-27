const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../../ui/update.js'), 'utf8');
const NEW = '0.8.7', CURRENT = '0.8.6';

// Only what the update popover uses. Markup given to innerHTML is kept aside and never becomes text.
class El {
  constructor(tag, cls = '') {
    this.tag = tag; this.children = []; this.parent = null; this.own = ''; this.html = '';
    this.id = ''; this.dataset = {}; this.attrs = {}; this.disabled = false; this.hidden = false;
    this.style = {setProperty() {}};
    const names = new Set(cls.split(' ').filter(Boolean));
    this.classList = {
      add:(...n) => n.forEach(x => names.add(x)), remove:(...n) => n.forEach(x => names.delete(x)),
      contains:n => names.has(n), toggle:(n, on) => { if (on) names.add(n); else names.delete(n); }
    };
  }
  set innerHTML(html) { this.html = html; }
  get textContent() { return this.own + this.children.map(c => c.textContent).join(''); }
  set textContent(text) { this.children = []; this.own = String(text); }
  all() { return [this, ...this.children.flatMap(c => c.all())]; }
  append(...els) {
    for (const el of els) for (const c of el.tag === 'fragment' ? el.children : [el]) { c.parent = this; this.children.push(c); }
  }
  replaceChildren(...els) { this.children = []; this.own = ''; this.append(...els); }
  querySelector() { return null; }
  setAttribute(k, v) { this.attrs[k] = v; }
  removeAttribute(k) { delete this.attrs[k]; }
  addEventListener(name, f) { this['on' + name] = f; }
  // A closed popover is not laid out.
  get offsetWidth() { return this.id === 'upop' && !this.classList.contains('open') ? 0 : this.parent ? this.parent.offsetWidth : 100; }
  contains(el) { return this.all().includes(el); }
  get isConnected() { return true; }
  focus() { this.doc.activeElement = this; }
}

function page({visible = false} = {}) {
  const parts = {'#upop':new El('div'), '#upd':new El('button'), '#updwrap':new El('div')};
  parts['#upop'].id = 'upop';
  for (const id of ['#ver', '#ver-sub', '#ver-go', '#ver-beta', '#channel', '#channel-row', '#channel-note', '#tab']) parts[id] = new El('div');
  parts['#updwrap'].append(parts['#upd'], parts['#upop']);
  const calls = [], waiting = [], toasts = [], events = {};
  const document = {activeElement:null, createDocumentFragment:() => new El('fragment'), getElementById:id => find('#' + id),
    addEventListener:(name, f) => { events[name] = f; }};
  const make = (tag, cls) => Object.assign(new El(tag, cls), {doc:document});
  for (const el of Object.values(parts)) el.doc = document;
  const find = id => id.startsWith('.seg ') ? parts['#tab'] : parts[id] || parts['#upop'].all().find(el => '#' + el.id === id) || null;
  const win = make('div');
  // The button and the popover hang in a box that is hidden while data-upd is empty.
  Object.defineProperty(parts['#upd'], 'offsetWidth', {get:() => win.dataset.upd ? 100 : 0});
  parts['#upd'].focus = () => { if (win.dataset.upd) document.activeElement = parts['#upd']; };
  const ctx = vm.createContext({
    document, $:find, win, performance:{now:() => 0}, setTimeout:f => f(),
    node:(tag, cls, text) => { const el = make(tag, cls); if (text != null) el.textContent = text; return el; },
    invoke:(name, args) => { calls.push(name); return new Promise((ok, no) => waiting.push({ok, no, args})); },
    refresh:async () => {}, toast:(...text) => toasts.push(text.join(' · ')), requestAnimationFrame:f => f(), closePop() {}, setPicker() {},
    window:{addEventListener:(name, f) => { events['window ' + name] = f; },
      __TAURI__:{window:{getCurrentWindow:() => ({isVisible:async () => visible})}}}
  });
  vm.runInContext(source, ctx);
  vm.runInContext('wireUpdate()', ctx);
  const pop = parts['#upop'];
  return {
    calls, waiting, toasts, events, pop, document, find,
    shown:() => win.dataset.upd, isOpen:() => pop.classList.contains('open'),
    escape() { vm.runInContext('closeUpdatePopover(true)', ctx); },
    render(update) { ctx.update = update; vm.runInContext('renderUpdate(update)', ctx); },
    open() { vm.runInContext("openUpdatePopover($('#upd'))", ctx); },
    title:() => pop.all().find(el => el.tag === 'h3').textContent,
    lines:() => pop.all().filter(el => el.tag === 'p').map(el => el.textContent),
    buttons:() => pop.all().filter(el => el.tag === 'button' && el.id !== 'upd-x').map(el => [el.id, el.textContent])
  };
}
const base = {configured:true, channel:'stable', current:CURRENT, available:null, notes:null, progress:null, message:null,
  interrupts:{}, failed:null, blocked:null};
// What the app may still send for these codes; the page has its own words.
const MESSAGE = 'Trying again will not help here.';
const blocked = (code, more) => ({...base, state:'error', available:NEW, message:MESSAGE, blocked:code, ...more});
const failed = (code, more) => ({...base, state:'idle',
  failed:{to:NEW, reason:'launchFailed', code, exe:'default', downloadUrl:''}, ...more});
const show = update => { const p = page(); p.render(update); p.open(); return p; };

const still = (current = CURRENT) => 'Seam is still on ' + current + ' and works as before.';
const ADMIN = 'The update can be installed only if that policy allows it. If an organization manages this computer, its administrator can help. ';
const TEXT = {
  smartAppControl:(to = NEW, current) => "Smart App Control, a Windows protection, didn't let the installer run. Windows could not confirm that Seam "
    + to + ' is safe. It may allow it later. ' + still(current),
  appControl:(to, current) => "An app control policy on this computer didn't let the installer run. " + ADMIN + still(current),
  policy:(to, current) => "A policy on this computer doesn't allow the installer to run. " + ADMIN + still(current)
};
const AGAIN = ['upd-go', 'Try again'], PAGE = ['upd-page', 'Download page'];

for (const [code, text] of Object.entries(TEXT)) {
  test(code + ', refused before Seam closed: own words and one way on', () => {
    const p = show(blocked(code));
    assert.equal(p.title(), 'Windows blocked the update');
    assert.deepEqual(p.lines(), [text()]);
    assert.deepEqual(p.buttons(), [AGAIN]);
    const go = p.find('#upd-go');
    assert.equal(go.classList.contains('btn-secondary'), true);
    assert.equal(go.classList.contains('btn-primary'), false);
    assert.equal(p.document.activeElement, p.pop, 'the button is not focused as the main action');
    assert.deepEqual(p.calls, [], 'nothing starts by itself');
    go.onclick();
    assert.deepEqual(p.calls, ['install_update']);
  });

  test(code + ', refused after Seam closed: the same words, and it looks for the update again', () => {
    const p = show(failed(code));
    assert.equal(p.title(), 'Seam 0.8.7 was not installed');
    assert.deepEqual(p.lines(), [text()]);
    assert.deepEqual(p.buttons(), [AGAIN]);
    assert.equal(p.document.activeElement, p.pop);
    assert.deepEqual(p.calls, []);
    p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, ['check_update']);
  });

  test(code + ': busy after a press, and the refusal again', async () => {
    const p = show(blocked(code));
    p.find('#upd-go').focus();
    p.find('#upd-go').onclick();
    let go = p.find('#upd-go');
    assert.equal(go.disabled, true);
    assert.equal(go.classList.contains('busy'), true);
    assert.equal(p.document.activeElement, p.pop, 'the focus stays in the popover');
    go.onclick();
    assert.deepEqual(p.calls, ['install_update'], 'one attempt at a time');
    p.render({...base, state:'downloading', available:NEW, progress:0.4});
    assert.equal(p.title(), 'Seam 0.8.7');
    p.render(blocked(code));
    p.waiting[0].no('refused');
    await new Promise(setImmediate);
    go = p.find('#upd-go');
    assert.deepEqual(p.lines(), [text()]);
    assert.deepEqual([go.disabled, go.classList.contains('busy')], [false, false]);
  });

  test(code + ': a version with markup stays text', () => {
    const to = '<b>0.8.7</b>', current = '<i>0.8.6</i>';
    for (const update of [blocked(code, {available:to, current}), failed(code, {current, failed:{...failed(code).failed, to}})]) {
      const p = show(update);
      assert.deepEqual(p.lines(), [text(to, current)]);
      assert.doesNotMatch(p.pop.all().map(el => el.html).join(''), /<b>|<i>/);
    }
  });
}

const OTHER = ['accessDenied', 'other', 'somethingNew', 'constructor', '__proto__', 'toString'];
for (const code of ['antivirus', ...OTHER]) {
  const buttons = code === 'antivirus' ? [AGAIN] : [PAGE, AGAIN];
  test('"' + code + '" keeps its words and buttons', () => {
    let p = show(blocked(code, {message:'The words of the app.'}));
    assert.deepEqual(p.lines(), ['The words of the app.']);
    assert.deepEqual(p.buttons(), buttons);
    p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, ['install_update']);

    p = show(failed(code));
    assert.deepEqual(p.lines(), [(code === 'antivirus' ? 'Security software on this computer stopped the installer. '
      : "The installer couldn't start. ") + still()]);
    assert.deepEqual(p.buttons(), buttons);
    p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, ['check_update']);
  });
}

test('an update that closed Seam and did not start keeps its words', () => {
  const p = show(failed(null, {failed:{to:NEW, reason:'notApplied', code:null, exe:'loose', downloadUrl:''}}));
  assert.equal(p.lines()[0], 'Seam closed to update, but the new version did not start. ' + still());
  assert.equal(p.lines().length, 2);
  assert.deepEqual(p.buttons(), [PAGE, AGAIN]);
});

test('an update that failed without a refusal keeps "Retry"', () => {
  const p = show(blocked(null, {message:'No connection.'}));
  assert.deepEqual(p.buttons(), [['upd-go', 'Retry']]);
});

test('nothing says that trying is useless or how to switch a protection off; only Smart App Control may change its mind', () => {
  for (const code of [...Object.keys(TEXT), 'antivirus', ...OTHER]) {
    for (const update of [blocked(code, Object.hasOwn(TEXT, code) ? {} : {message:'The words of the app.'}), failed(code)]) {
      const text = show(update).pop.textContent;
      assert.doesNotMatch(text, /will not help|won't help/i);
      assert.doesNotMatch(text, /(switch|turn)\w*\b.*\boff\b|disabl|deactivat|bypass/i);
      assert.doesNotMatch(text, /signed|signature|doesn't know/i, 'only what Seam knows');
      assert.equal(/allow it later/.test(text), code === 'smartAppControl', code);
    }
  }
  assert.doesNotMatch(source, /will not help/);
});

// `blockedKnown`: an old refusal, remembered from before. Settings says it; nothing else does by itself.
const known = (code = 'smartAppControl', more) => blocked(code, {blockedKnown:true, ...more});
const quiet = p => assert.deepEqual([p.shown(), p.isOpen()], ['', false]);
const settled = () => new Promise(setImmediate);
const details = p => { p.find('#ver-go').focus(); p.find('#ver-go').onclick(); };

test('install asks for the displayed version, including after an interruption warning', () => {
  for (const update of [known(), blocked('policy'), {...base, state:'available', available:NEW},
    {...base, state:'ready', available:NEW}, blocked(null), known('policy', {interrupts:{audio:true}})]) {
    const p = show(update);
    p.find('#upd-go').onclick();
    if (update.interrupts.audio) p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, ['install_update']);
    assert.equal(p.waiting[0].args?.expectedVersion, NEW);
  }
});

test('a stale Try again button cannot install the replacement offer', () => {
  const p = show(known());
  const retry = p.find('#upd-go');
  p.render({...base, state:'available', available:'0.8.8'});
  retry.onclick();
  assert.deepEqual(p.calls, []);
  p.find('#upd-go').onclick();
  assert.equal(p.waiting[0].args.expectedVersion, '0.8.8');
});

for (const available of [NEW, '0.8.8']) {
  test('retrying failed ' + NEW + ' only focuses install for the same version, offered ' + available, async () => {
    for (const cached of [false, true]) {
      const offer = failed('policy', {state:'available', available});
      const p = show(cached ? offer : failed('policy'));
      p.find('#upd-go').focus();
      const retry = p.find('#upd-go').onclick();
      if (!cached) {
        p.render(offer);
        p.waiting[0].ok(offer);
      }
      await retry;
      assert.equal(p.title(), 'Seam ' + available);
      assert.equal(p.find('#upd-go').textContent, 'Install and restart');
      assert.equal(p.document.activeElement.id, available === NEW ? 'upd-go' : 'upop');
      assert.deepEqual(p.calls, cached ? [] : ['check_update']);
      p.find('#upd-go').onclick();
      assert.equal(p.waiting.at(-1).args.expectedVersion, available);
    }
  });
}

test('a replacement offer does not inherit keyboard focus from Try again or Install anyway', () => {
  for (const confirm of [false, true]) {
    const p = page();
    const interrupts = {audio:true};
    p.render(known('policy', {interrupts}));
    details(p);
    if (confirm) p.find('#upd-go').onclick();
    const old = p.find('#upd-go');
    old.focus();
    p.render({...base, state:'available', available:'0.8.8', interrupts});
    assert.equal(p.document.activeElement, p.pop);
    assert.equal(p.title(), 'Seam 0.8.8');
    assert.deepEqual(p.buttons(), [['upd-go', 'Install anyway']]);
    old.onclick();
    assert.deepEqual(p.calls, []);
    p.find('#upd-go').onclick();
    assert.equal(p.waiting[0].args.expectedVersion, '0.8.8');
  }
});

test('Retry after a download failure asks before interrupting a newly active transfer', async () => {
  const p = page();
  p.render(known('policy'));
  details(p);
  p.find('#upd-go').onclick();
  p.render({...base, state:'downloading', available:NEW});
  const error = blocked(null, {message:'Download failed.'});
  p.render(error);
  p.waiting[0].no('Download failed.');
  await settled();
  p.render({...error, interrupts:{transfer:true}});
  p.find('#upd-go').focus();
  p.find('#upd-go').onclick();
  assert.deepEqual(p.calls, ['install_update']);
  assert.deepEqual(p.lines(), ['Restarting interrupts a file transfer']);
  assert.deepEqual(p.buttons(), [['upd-go', 'Install anyway']]);
  assert.equal(p.document.activeElement, p.pop);
  p.find('#upd-go').onclick();
  assert.deepEqual(p.calls, ['install_update', 'install_update']);
  assert.equal(p.waiting[1].args.expectedVersion, NEW);
  p.render({...base, state:'downloading', available:NEW});
  p.render(error);
  assert.deepEqual(p.buttons(), [['upd-go', 'Retry']]);
});

test('a download retry confirmation belongs only to the version on screen', () => {
  const error = blocked(null, {interrupts:{cursor:true}});
  const p = show(error);
  p.find('#upd-go').onclick();
  const confirm = p.find('#upd-go');
  assert.equal(confirm.textContent, 'Install anyway');
  confirm.focus();
  p.render({...error, available:'0.8.8'});
  assert.deepEqual(p.buttons(), [['upd-go', 'Retry']]);
  assert.equal(p.document.activeElement, p.pop);
  confirm.onclick();
  assert.deepEqual(p.calls, []);
});

for (const [flag, activity] of Object.entries({cursor:'the shared cursor', audio:'audio', transfer:'a file transfer'})) {
  test('Try again after a refusal asks before interrupting ' + activity, () => {
    const p = show(blocked('smartAppControl'));
    // Activity can start after opening the popover.
    p.render(blocked('smartAppControl', {interrupts:{[flag]:true}}));
    p.find('#upd-go').focus();
    p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, []);
    assert.deepEqual(p.lines(), ['Restarting interrupts ' + activity]);
    assert.deepEqual(p.buttons(), [['upd-go', 'Install anyway']]);
    assert.ok(p.find('#upd-go').classList.contains('btn-secondary'));
    assert.equal(p.document.activeElement, p.pop);
    p.find('#upd-go').onclick();
    assert.deepEqual(p.calls, ['install_update']);
    assert.equal(p.find('#upd-go').disabled, true);
    p.render({...base, state:'downloading', available:NEW});
    p.render(blocked('smartAppControl'));
    assert.deepEqual(p.buttons(), [AGAIN]);
  });
}

test('retry from Settings tracks live interruptions and closing cancels confirmation', () => {
  const p = page();
  p.render(known('policy', {interrupts:{audio:true, transfer:true}}));
  details(p);
  p.find('#upd-go').onclick();
  assert.deepEqual(p.lines(), ['Restarting interrupts audio and a file transfer']);
  p.render(known('policy'));
  assert.deepEqual(p.lines(), []);
  assert.deepEqual(p.buttons(), [['upd-go', 'Install and restart']]);
  p.escape();
  quiet(p);
  details(p);
  assert.deepEqual(p.buttons(), [AGAIN]);
  assert.deepEqual(p.calls, []);
});

for (const code of Object.keys(TEXT)) {
  test(code + ', known from before: only the Settings row says it, and Details opens the same popover', async () => {
    const p = page({visible:true});
    p.render(known(code));
    await settled();
    quiet(p);
    assert.deepEqual(p.toasts, []);
    assert.equal(p.find('#ver-sub').textContent, '0.8.7 was blocked by Windows');
    assert.deepEqual([p.find('#ver-go').hidden, p.find('#ver-go').textContent], [false, 'Details']);
    details(p);
    assert.deepEqual([p.shown(), p.isOpen()], ['error', true]);
    assert.equal(p.find('#upd').attrs['aria-label'], 'Windows blocked the update');
    assert.equal(p.title(), 'Windows blocked the update');
    assert.deepEqual(p.lines(), [TEXT[code]()]);
    assert.deepEqual(p.buttons(), [AGAIN]);
    assert.equal(p.document.activeElement, p.pop);
    assert.deepEqual([p.calls, p.toasts], [[], []]);
  });
}

for (const [name, value] of Object.entries({missing:undefined, false:false, '"true"':'true', 1:1, null:null, object:{}})) {
  test('blockedKnown ' + name + ' is a fresh refusal', async () => {
    const p = page({visible:true});
    p.render(value === undefined ? blocked('policy') : known('policy', {blockedKnown:value}));
    await settled();
    assert.equal(p.shown(), 'error');
    assert.deepEqual(p.toasts, ['Windows blocked the update · See Settings']);
    p.open();
    p.escape();
    assert.equal(p.shown(), 'error', 'the button stays');
    assert.equal(p.document.activeElement, p.find('#upd'));
  });
}

const CLOSE = {
  'the x':[p => p.find('#upd-x').onclick(), '#ver-go'],
  Escape:[p => p.escape(), '#ver-go'],
  'the title-bar button':[p => { p.find('#upd').focus(); p.find('#upd').onclick(); }, '#ver-go'],
  'a click outside':[p => p.events.pointerdown({target:new El('div')})],
  'the window losing the focus':[p => p.events['window blur']()],
  'the focus moving on':[p => { p.find('#tab').focus(); p.pop.onfocusout({relatedTarget:p.find('#tab')}); }, '#tab']
};
for (const [name, [close, focus]] of Object.entries(CLOSE)) {
  test('a known refusal closed by ' + name + ' takes its button away and can be opened again', () => {
    const p = page();
    p.render(known());
    for (let i = 0; i < 2; i++) {
      details(p);
      assert.deepEqual([p.shown(), p.isOpen()], ['error', true]);
      close(p);
      quiet(p);
      if (focus) assert.equal(p.document.activeElement, p.find(focus));
      p.render(known());
      quiet(p);
    }
    assert.deepEqual(p.calls, []);
  });
}

test('trying a known refusal again: busy, downloading, and a fresh refusal in the open popover', async () => {
  const p = page({visible:true});
  p.render(known());
  details(p);
  p.find('#upd-go').onclick();
  assert.deepEqual(p.calls, ['install_update']);
  assert.equal(p.find('#upd-go').disabled, true);
  p.render({...base, state:'downloading', available:NEW, progress:0.4});
  assert.deepEqual([p.shown(), p.isOpen()], ['downloading', true]);
  p.render(blocked('smartAppControl', {blockedKnown:false}));
  p.waiting[0].no('refused');
  await settled();
  assert.deepEqual([p.shown(), p.isOpen()], ['error', true]);
  assert.deepEqual(p.lines(), [TEXT.smartAppControl()]);
  assert.equal(p.find('#upd-go').disabled, false);
  assert.deepEqual(p.toasts, []);
  p.escape();
  assert.equal(p.shown(), 'error', 'a fresh refusal keeps its button');
});

test('a refusal that becomes known in the open popover changes nothing until it closes', () => {
  const p = page();
  p.render(blocked('policy'));
  p.open();
  const go = p.find('#upd-go');
  go.focus();
  p.render(known('policy'));
  assert.deepEqual([p.shown(), p.isOpen()], ['error', true]);
  assert.equal(p.find('#upd-go'), go);
  assert.equal(p.document.activeElement, go);
  p.escape();
  quiet(p);
  assert.equal(p.document.activeElement, p.find('#tab'), 'the button that opened it is gone');
});

test('a refusal that becomes known while closed goes quiet; the next fresh one speaks once', async () => {
  const p = page({visible:true}), text = 'Windows blocked the update · See Settings';
  p.render(blocked('policy')); await settled();
  assert.deepEqual([p.shown(), p.toasts], ['error', [text]]);
  p.render(known('policy')); await settled();
  quiet(p);
  assert.deepEqual(p.toasts, [text]);
  for (let i = 0; i < 2; i++) { p.render(blocked('policy')); await settled(); }
  assert.deepEqual([p.shown(), p.toasts], ['error', [text, text]]);
});

test('a toast that was about to show stays away when the refusal is a known one', async () => {
  const p = page({visible:true});
  p.render(blocked('policy'));
  p.render(known('policy'));
  await settled();
  assert.deepEqual(p.toasts, []);
});

test('the x hides the button of a fresh refusal only until the next one', () => {
  const p = page();
  p.render(blocked('policy'));
  p.open();
  p.find('#upd-x').onclick();
  assert.equal(p.shown(), '', 'dismissed');
  p.render(blocked('policy'));
  assert.equal(p.shown(), '');
  p.render(known('policy'));
  details(p);
  p.find('#upd-x').onclick();
  p.render(blocked('policy'));
  assert.equal(p.shown(), 'error', 'dismissing the known one hides no later refusal');
});

test('blockedKnown means nothing without a refusal, or beside an update that closed Seam', async () => {
  const p = page({visible:true});
  p.render({...base, state:'available', available:'0.8.8', blockedKnown:true});
  assert.equal(p.shown(), 'available');
  p.render(blocked(null, {blockedKnown:true}));
  assert.equal(p.shown(), 'error');
  p.render(failed('policy', {state:'error', available:NEW, blocked:'policy', blockedKnown:true}));
  await settled();
  assert.equal(p.shown(), 'failed');
  assert.deepEqual(p.toasts, ['0.8.7 was not installed · See Settings']);
  p.open();
  p.escape();
  assert.equal(p.shown(), 'failed');
});
