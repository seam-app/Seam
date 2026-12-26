const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');
const vm = require('node:vm');

const source = fs.readFileSync(path.join(__dirname, '../../ui/connection.js'), 'utf8');
const NOW = 1_800_000_000_000, SEC = 1000, MIN = 60 * SEC, HOUR = 60 * MIN, DAY = 24 * HOUR;
const OLD = 'Seam is on its slower route to ';

// Only what renderPeers and openPop use. Markup given to innerHTML is kept aside and never becomes text.
class El {
  constructor(tag, cls = '') {
    this.tag = tag; this.children = []; this.parent = null; this.own = ''; this.html = '';
    this.dataset = {}; this.style = {}; this.attrs = {}; this.offsetHeight = 100;
    const names = new Set(cls.split(' ').filter(Boolean));
    this.classList = {
      add:(...n) => n.forEach(x => names.add(x)), remove:(...n) => n.forEach(x => names.delete(x)),
      contains:n => names.has(n), toggle:(n, on) => { if (on) names.add(n); else names.delete(n); }
    };
  }
  set innerHTML(html) { this.html = html; }
  get textContent() { return this.own + this.children.map(c => c.textContent).join(''); }
  set textContent(text) { this.replaceChildren(); this.own = String(text); }
  get firstChild() { return this.children[0] || (this.html ? new El('svg') : null); }
  get isConnected() { return !!this.parent; }
  querySelector() { return new El('stub'); }
  setAttribute(k, v) { this.attrs[k] = v; }
  removeAttribute(k) { delete this.attrs[k]; }
  contains(el) { return el === this || this.children.some(c => c.contains(el)); }
  getBoundingClientRect() { return {left:0, top:0, right:200, height:480}; }
  remove() { if (this.parent) this.parent.children = this.parent.children.filter(c => c !== this); this.parent = null; }
  put(at, els) { for (const el of els) { el.remove(); el.parent = this; } this.children.splice(at, 0, ...els); }
  append(...els) { this.put(this.children.length, els); }
  prepend(...els) { this.put(0, els); }
  after(...els) { els.forEach(el => el.remove()); this.parent.put(this.parent.children.indexOf(this) + 1, els); }
  insertBefore(el, before) { el.remove(); this.put(before ? this.children.indexOf(before) : this.children.length, [el]); }
  replaceChildren(...els) { for (const c of [...this.children]) c.remove(); this.own = ''; this.append(...els); }
}

function page(peer = {}) {
  const parts = {'#peers':new El('ul'), '#peer-count':new El('span'), '#qpop':new El('div')};
  const local = {id:'local', name:'Here', os:'win', online:true, index:0};
  const remote = {id:'far', name:'Far', os:'mac', online:true, index:1, link:{rttMs:3, transport:'tcp-fallback'}, ...peer};
  const clock = {now:NOW};
  const node = (tag, cls, text) => { const el = new El(tag, cls); if (text != null) el.textContent = text; return el; };
  const ctx = vm.createContext({
    $:selector => parts[selector], node, icon:(_, cls) => node('span', cls), ICON:{}, win:new El('div'),
    document:{activeElement:null}, performance:{now:() => 0}, Date:{now:() => clock.now},
    snapshot:{local:{id:'local'}, activeHost:'local', options:{}}, hovered:null, setHover() {}, toast() {},
    peerRows:new Map(), hosts:new Map([['local', local], ['far', remote]]), hostOf:id => ctx.hosts.get(id),
    setTimeout() {}, clearTimeout() {}
  });
  vm.runInContext(source, ctx);
  const row = id => parts['#peers'].children.find(r => r.dataset.host === id);
  return {
    ctx, local, remote, clock, row, pop:parts['#qpop'],
    render() { vm.runInContext('renderPeers()', ctx); },
    open() { vm.runInContext("openPop('far')", ctx); },
    line:id => row(id).children.filter(c => c.tag === 'small').map(c => c.textContent),
    labels:() => parts['#qpop'].children.filter(c => c.tag === 'dl').flatMap(c => c.children)
      .filter(c => c.tag === 'dt').map(c => c.textContent),
    paragraphs:() => parts['#qpop'].children.filter(c => c.tag === 'p').map(c => c.textContent)
  };
}
const since = ago => ({sinceMs:NOW - ago});
const three = (first, name = 'Far') => [first,
  'Fast packets between this computer and ' + name + ' are not getting through, so the cursor may lag.',
  'Usually a firewall, a VPN or the network blocks UDP between the two computers. Seam returns to the fast path by itself once UDP gets through again.'];

const ways = {
  out:(name = 'Far') => 'From this computer: slow (TCP). From ' + name + ': probably fast (UDP).',
  in:(name = 'Far') => 'From this computer: fast (UDP). From ' + name + ': probably slow (TCP).',
  both:(name = 'Far') => 'From this computer: slow (TCP). From ' + name + ': probably slow (TCP).'
};
const four = (first, direction, name = 'Far') => {
  const [head, ...rest] = three(first, name);
  return [head, ways[direction](name), ...rest];
};
const LABELS = ['Input (est. one-way)', 'Round trip', 'RTT jitter', 'UDP loss (in)', 'Transport', 'Address'];
const LABELS_OUT = LABELS.map(l => l === 'Transport' ? 'Transport (out)' : l);
const linkFor = direction => ({rttMs:3, transport:direction === 'in' ? 'udp' : 'tcp-fallback'});

for (const [ago, words] of [
  [0, 'less than a minute'], [MIN - 1, 'less than a minute'], [MIN, '1 min'], [12 * MIN, '12 min'],
  [HOUR - 1, '59 min'], [HOUR, '1 h'], [HOUR + MIN, '1 h 1 min'], [2 * HOUR, '2 h'], [2 * HOUR + MIN - 1, '2 h'],
  [2 * HOUR + 5 * MIN, '2 h 5 min'], [DAY - 1, '23 h 59 min'], [DAY, '1 day'], [2 * DAY - 1, '1 day'],
  [2 * DAY, '2 days'], [3 * DAY + HOUR, '3 days'], [30 * DAY, '30 days']
]) {
  test('slow channel for ' + ago + ' ms reads "' + words + '"', () => {
    const p = page({slowChannel:since(ago)});
    p.render(); p.open();
    assert.deepEqual(p.line('far'), ['Slow channel for ' + words]);
    assert.deepEqual(p.paragraphs(), three('Slow channel for ' + words));
  });
}

for (const [name, value] of Object.entries({
  missing:undefined, null:null, string:'slow', 'empty string':'', number:5, zero:0, true:true, false:false,
  array:[], 'array with a time':[{sinceMs:NOW}]
})) {
  test('slowChannel that is not an object is absent: ' + name, () => {
    const p = page({slowChannel:value});
    p.render(); p.open();
    assert.deepEqual(p.line('far'), []);
    assert.equal(p.row('far').classList.contains('slow'), false);
    assert.equal(p.paragraphs().length, 1);
    assert.ok(p.paragraphs()[0].startsWith(OLD + 'Far: '));
  });
}

for (const [name, value] of Object.entries({
  missing:{}, null:{sinceMs:null}, string:{sinceMs:String(NOW - MIN)}, NaN:{sinceMs:NaN}, Infinity:{sinceMs:Infinity},
  '-Infinity':{sinceMs:-Infinity}, zero:{sinceMs:0}, negative:{sinceMs:-5}, future:{sinceMs:NOW + 1},
  object:{sinceMs:{}}, array:{sinceMs:[NOW - MIN]}, boolean:{sinceMs:true},
  'the first millisecond of 1970':{sinceMs:1}, 'over 30 days':since(30 * DAY + 1),
  'only under __proto__':JSON.parse(`{"__proto__":{"sinceMs":${NOW - MIN}}}`),
  'only under constructor':JSON.parse(`{"constructor":{"sinceMs":${NOW - MIN}}}`)
})) {
  test('slowChannel with an unusable time says so without one: ' + name, () => {
    const p = page({slowChannel:value});
    p.render(); p.open();
    assert.deepEqual(p.line('far'), ['Slow channel']);
    assert.deepEqual(p.paragraphs(), three('Slow channel'));
  });
}

test('never on this computer, an offline one or another version', () => {
  const p = page({slowChannel:since(MIN)});
  p.local.slowChannel = since(MIN);
  p.render();
  assert.deepEqual(p.line('local'), []);
  assert.deepEqual(p.line('far'), ['Slow channel for 1 min']);
  p.remote.online = false;
  p.render();
  assert.deepEqual(p.line('far'), []);
  for (const online of [true, false]) for (const compat of ['older', 'newer']) {
    Object.assign(p.remote, {online, compat});
    p.render(); p.open();
    assert.deepEqual(p.line('far'), []);
    assert.doesNotMatch(p.pop.textContent, /Slow channel|Fast packets/);
  }
});

test('a slowChannel under the __proto__ key of a peer shows nothing', () => {
  // page() copies the peer with a spread, as receive() in app.js does.
  const p = page(JSON.parse(`{"__proto__":{"slowChannel":{"sinceMs":${NOW - MIN}}}}`));
  assert.ok(Object.hasOwn(p.remote, '__proto__'));
  p.render(); p.open();
  assert.deepEqual(p.line('far'), []);
  assert.doesNotMatch(p.pop.textContent, /Slow channel|Fast packets/);
});

test('appears, moves on and disappears in the row and in an open popover', () => {
  const p = page();
  p.render(); p.open();
  const row = p.row('far');
  assert.deepEqual(p.line('far'), []);
  assert.ok(p.paragraphs()[0].startsWith(OLD));

  p.remote.slowChannel = since(5 * SEC);
  p.render();
  assert.deepEqual(p.line('far'), ['Slow channel for less than a minute']);
  assert.deepEqual(p.paragraphs(), three('Slow channel for less than a minute'));

  p.clock.now += 12 * MIN;
  p.render();
  assert.deepEqual(p.line('far'), ['Slow channel for 12 min']);
  assert.deepEqual(p.paragraphs(), three('Slow channel for 12 min'));

  delete p.remote.slowChannel;
  p.remote.link = {rttMs:3, transport:'udp'};
  p.render();
  assert.equal(p.row('far'), row, 'the row element, and with it the focus, stays');
  assert.deepEqual(p.line('far'), []);
  assert.equal(row.classList.contains('slow'), false);
  assert.deepEqual(p.paragraphs(), []);
  assert.equal(p.pop.classList.contains('open'), true);
});

test('works together with the link hint and the AWDL tip', () => {
  const p = page({slowChannel:since(MIN), linkHint:'unstable'});
  p.render(); p.open();
  assert.deepEqual(p.paragraphs(), [...three('Slow channel for 1 min'), 'This connection is unsteady right now.']);
  p.remote.linkHint = 'peerAwdl';
  p.render();
  assert.deepEqual(p.paragraphs(), three('Slow channel for 1 min'));
  const last = p.pop.children.at(-1);
  assert.equal(last.classList.contains('tip'), true);
  assert.match(last.textContent, /What helps/);
});

test('a computer name with markup stays text', () => {
  const name = '<b>Far</b>';
  const p = page({name, slowChannel:since(MIN)});
  p.render(); p.open();
  assert.deepEqual(p.paragraphs(), three('Slow channel for 1 min', name));
  const html = el => el.html + el.children.map(html).join('');
  assert.doesNotMatch(html(p.pop) + html(p.row('far')), /<b>/);
});

for (const direction of Object.keys(ways)) {
  test('direction "' + direction + '" says which way is slow, in the popover only', () => {
    const p = page({slowChannel:{...since(12 * MIN), direction}, link:linkFor(direction)});
    p.render(); p.open();
    assert.deepEqual(p.line('far'), ['Slow channel for 12 min']);
    assert.deepEqual(p.paragraphs(), four('Slow channel for 12 min', direction));
    assert.deepEqual(p.labels(), LABELS_OUT);
  });

  test('direction "' + direction + '" is shown with an unusable time too', () => {
    for (const sinceMs of [undefined, null, 0, NOW + 1, String(NOW)]) {
      const p = page({slowChannel:{sinceMs, direction}, link:linkFor(direction)});
      p.render(); p.open();
      assert.deepEqual(p.line('far'), ['Slow channel']);
      assert.deepEqual(p.paragraphs(), four('Slow channel', direction));
      assert.deepEqual(p.labels(), LABELS_OUT);
    }
  });
}

for (const [name, json] of Object.entries({
  missing:'{}', 'another string':'{"direction":"sideways"}', 'empty string':'{"direction":""}',
  'other case':'{"direction":"In"}', 'upper case':'{"direction":"BOTH"}', 'extra space':'{"direction":"out "}',
  number:'{"direction":1}', null:'{"direction":null}', true:'{"direction":true}', array:'{"direction":["in"]}',
  object:'{"direction":{"in":true}}', '"constructor"':'{"direction":"constructor"}', '"__proto__"':'{"direction":"__proto__"}',
  'only under __proto__':'{"__proto__":{"direction":"in"}}'
})) {
  test('an unknown direction leaves the popover as it was: ' + name, () => {
    for (const transport of ['udp', 'tcp-fallback']) {
      const p = page({slowChannel:Object.assign(JSON.parse(json), since(12 * MIN)), link:{rttMs:3, transport}});
      p.render(); p.open();
      assert.deepEqual(p.line('far'), ['Slow channel for 12 min']);
      assert.deepEqual(p.paragraphs(), three('Slow channel for 12 min'));
      assert.deepEqual(p.labels(), LABELS);
    }
  });
}

test('no direction on an offline computer, another version or a malformed slowChannel', () => {
  const slowChannel = {...since(MIN), direction:'in'};
  for (const peer of [{slowChannel, online:false}, {slowChannel, compat:'older'}, {slowChannel, compat:'newer'},
    {slowChannel:[slowChannel]}, {slowChannel:'in'}, {}]) {
    const p = page(peer);
    p.render(); p.open();
    assert.doesNotMatch(p.pop.textContent, /From this computer|Transport \(out\)/);
  }
  const p = page();
  p.local.slowChannel = slowChannel;
  p.render();
  vm.runInContext("openPop('local')", p.ctx);
  assert.equal(p.pop.textContent, '');
});

test('the direction and the time change in an open popover, and both go away', () => {
  const p = page({slowChannel:{...since(12 * MIN), direction:'out'}});
  p.render(); p.open();
  const row = p.row('far');
  for (const [direction, ago, words] of [['both', 12 * MIN, '12 min'], ['in', 2 * MIN, '2 min'], ['out', 5 * SEC, 'less than a minute']]) {
    p.remote.slowChannel = {...since(ago), direction};
    p.remote.link = linkFor(direction);
    p.render();
    assert.deepEqual(p.line('far'), ['Slow channel for ' + words]);
    assert.deepEqual(p.paragraphs(), four('Slow channel for ' + words, direction));
    assert.deepEqual(p.labels(), LABELS_OUT);
  }
  p.remote.slowChannel = since(MIN);
  p.render();
  assert.deepEqual(p.paragraphs(), three('Slow channel for 1 min'));
  assert.deepEqual(p.labels(), LABELS);
  p.remote.slowChannel = {...since(MIN), direction:'in'};
  p.remote.link = linkFor('in');
  p.render();
  assert.deepEqual(p.labels(), LABELS_OUT);
  delete p.remote.slowChannel;
  p.render();
  assert.deepEqual(p.paragraphs(), []);
  assert.deepEqual(p.labels(), LABELS);
  assert.equal(p.row('far'), row, 'the row element, and with it the focus, stays');
  assert.equal(p.pop.classList.contains('open'), true);
});

test('the direction works together with the hints, and a name with markup stays text', () => {
  const name = '<b>Far</b>';
  const p = page({name, slowChannel:{...since(MIN), direction:'in'}, link:linkFor('in'), linkHint:'unstable'});
  p.render(); p.open();
  assert.deepEqual(p.paragraphs(), [...four('Slow channel for 1 min', 'in', name), 'This connection is unsteady right now.']);
  p.remote.linkHint = 'peerAwdl';
  p.render();
  assert.deepEqual(p.paragraphs(), four('Slow channel for 1 min', 'in', name));
  const tip = p.pop.children.at(-1);
  assert.equal(tip.classList.contains('tip'), true);
  p.remote.slowChannel = {...since(MIN), direction:'both'};
  p.render();
  assert.equal(p.pop.children.at(-1), tip, 'the tip, and with it the focus on its button, stays');
  const html = el => el.html + el.children.map(html).join('');
  assert.doesNotMatch(html(p.pop), /<b>/);
});
