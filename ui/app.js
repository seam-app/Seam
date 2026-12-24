/* ---------- icons ---------- */
const ICON = {
  info12:'<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.2"><circle cx="6" cy="6" r="5.4"/><path d="M6 5.2v3.4M6 3.4v.4"/></svg>',
  i10:'<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"><path d="M5 4.4v3.2M5 2.4v.2"/></svg>',
  lock:'<svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2"><rect x="3" y="7" width="10" height="7" rx="1.5"/><path d="M5.5 7V5a2.5 2.5 0 015 0v2"/></svg>',
  lock10:'<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.1"><rect x="1.8" y="4.4" width="6.4" height="4.6" rx="1"/><path d="M3.3 4.4V3.1a1.7 1.7 0 013.4 0v1.3"/></svg>',
  spk:'<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round"><path d="M1.5 4.4h2L6.3 2v8L3.5 7.6h-2z"/></svg>',
  spkOn12:'<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.1" stroke-linejoin="round" stroke-linecap="round"><path d="M1.5 4.4h2L6.3 2v8L3.5 7.6h-2z"/><path d="M8.2 4.3a2.4 2.4 0 010 3.4M9.8 2.8a4.6 4.6 0 010 6.4"/></svg>',
  spkOn:'<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" stroke-linecap="round"><path d="M1.8 5.2h2.4L7.4 2.5v9L4.2 8.8H1.8z"/><path d="M9.6 5a2.8 2.8 0 010 4M11.4 3.2a5.4 5.4 0 010 7.6"/></svg>',
  spkOff:'<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round" stroke-linecap="round"><path d="M1.8 5.2h2.4L7.4 2.5v9L4.2 8.8H1.8z"/><path d="M9.5 5.5l3 3M12.5 5.5l-3 3"/></svg>',
  wifi:'<svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M1.8 6.2a9 9 0 0112.4 0M4 8.6a5.8 5.8 0 018 0M6.2 11a2.6 2.6 0 013.6 0"/><circle cx="8" cy="13" r=".6" fill="currentColor"/></svg>',
  chev:'<svg width="10" height="10" viewBox="0 0 10 10" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M2.5 4l2.5 2.5L7.5 4"/></svg>',
  close:'<svg width="10" height="10" viewBox="0 0 10 10" stroke="currentColor" stroke-width="1.2"><path d="M1 1l8 8M9 1L1 9"/></svg>',
  update:'<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M11.5 7A4.5 4.5 0 113.2 4.6M2.8 2v2.8h2.8"/></svg>',
  win: '<svg width="14" height="14" viewBox="0 0 16 16" fill="currentColor"><rect x="1.5" y="1.5" width="6" height="6" rx=".6"/><rect x="8.5" y="1.5" width="6" height="6" rx=".6"/><rect x="1.5" y="8.5" width="6" height="6" rx=".6"/><rect x="8.5" y="8.5" width="6" height="6" rx=".6"/></svg>',
  mac: '<svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round"><path d="M6 4v8M10 4v8M4 6h8M4 10h8M6 4A2 2 0 1 0 4 6M10 4A2 2 0 1 1 12 6M4 10A2 2 0 1 0 6 12M12 10A2 2 0 1 1 10 12"/></svg>',
  linux: '<svg width="14" height="14" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round"><path d="M8 1.8c-1.6 0-2.5 1.2-2.5 2.9 0 1.5-.3 2.2-1.2 3.6-.9 1.4-1.3 2.6-1.3 3.7 0 .9.5 1.5 1.3 1.5h7.4c.8 0 1.3-.6 1.3-1.5 0-1.1-.4-2.3-1.3-3.7-.9-1.4-1.2-2.1-1.2-3.6 0-1.7-.9-2.9-2.5-2.9z"/><path d="M6.7 5h.01M9.3 5h.01M7 7l1 .7 1-.7"/></svg>',
  copy: '<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2"><rect x="4.5" y="4.5" width="7.5" height="7.5" rx="1.5"/><path d="M9.5 2.5V2a.5.5 0 00-.5-.5H2.5a1 1 0 00-1 1V9a.5.5 0 00.5.5h.5"/></svg>',
  text: '<svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M3 4.5h10M3 8h10M3 11.5h6"/></svg>',
  picture: '<svg width="16" height="16" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linejoin="round"><rect x="2" y="3" width="12" height="10" rx="1.5"/><path d="M2.5 11.5L6 8l2.5 2.5L10.5 8.5l3 3"/><circle cx="10.8" cy="5.9" r=".9"/></svg>',
  check: '<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4"><path d="M2.5 7.4l3 3 6-6.4"/></svg>',
  cursor: '<svg width="14" height="18" viewBox="0 0 14 18"><path d="M1 1v14l3.6-3.4 2.4 5.4 2.2-1-2.4-5.3H12z" fill="currentColor" stroke="#000" stroke-width="1" stroke-linejoin="round"/></svg>',
  eye:  '<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M1 7s2.2-4 6-4 6 4 6 4-2.2 4-6 4-6-4-6-4z"/><circle cx="7" cy="7" r="1.8"/></svg>',
  down: '<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M7 2v8M3.5 6.5L7 10l3.5-3.5M2.5 12.5h9"/></svg>',
  up:   '<svg width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2"><path d="M7 10V2M3.5 5.5L7 2l3.5 3.5M2.5 12.5h9"/></svg>',
  info: '<svg width="14" height="14" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.1"><circle cx="6" cy="6" r="5.4"/><path d="M6 5.2v3.4M6 3.4v.4"/></svg>'
};

const $ = selector => document.querySelector(selector);
const $$ = selector => [...document.querySelectorAll(selector)];
const win = $('#win'), canvas = $('#canvas');
const hosts = new Map();
const peerRows = new Map();
const hostOf = id => hosts.get(id);
const allDisplays = () => [...hosts.values()].flatMap(host => host.displays);
// The snapshot says "Windows", "MacOs" or "Linux". Anything unknown is drawn as a Mac, as before Linux existed.
const osIcon = os => { const name = String(os).toLowerCase(); return name.startsWith('win') ? 'win' : name.startsWith('lin') ? 'linux' : 'mac'; };
// Window controls and key names: Linux uses the Windows set (PC keyboard, controls on the right).
const osChrome = os => osIcon(os) === 'mac' ? 'mac' : 'win';
let snapshot, drag, queuedSnapshot, conflicted = false, applying = false, optionsPending = false;
let fit = {x:0, y:0, scale:.1, ox:0, oy:0};


function node(tag, cls, text) {
  const element = document.createElement(tag);
  if (cls) element.className = cls;
  if (text != null) element.textContent = text;
  return element;
}
function icon(os, cls) {
  const element = node('span', cls);
  element.innerHTML = ICON[os];
  return element;
}
function receive(next) {
  const inventory = s => [s.local,...s.peers.filter(h=>h.online)]
    .flatMap(h=>(h.displays || []).map(d=>[h.id,d.id,d.width,d.height,d.scale].join('/'))).sort().join('|');
  const topologyChanged = snapshot && inventory(snapshot) !== inventory(next);
  if (drag && !topologyChanged) { queuedSnapshot = next; renderUpdate(next.update); return; }
  if (drag) { queuedSnapshot = null; drag.cancel(); }
  // The join code can change while the space stays the same one (a new code, a removal).
  const sameSpace = !!snapshot && !!snapshot.space === !!next.space && snapshot.space?.ownerId === next.space?.ownerId;
  const preserve = sameSpace && !topologyChanged && isDirty();
  if (topologyChanged) { keyMove = submittedLayout = null; layoutErrors.clear(); }
  if (sameSpace) {
    for (const old of snapshot.peers) {
      if (old.id !== next.local.id && old.online && next.peers.find(p => p.id === old.id)?.online === false) {
        toast(old.name + ' disconnected', snapshot.activeHost === old.id && next.activeHost === next.local.id ? 'Input returned' : '', osIcon(old.os));
      }
    }
  }
  const layoutChanged = !snapshot || next.layout.version !== snapshot.layout.version ||
    next.layout.updatedBy !== snapshot.layout.updatedBy || !sameSpace;
  if (!preserve) conflicted = false;
  else if (layoutChanged) conflicted = true;

  if (!sameSpace) { resetArrange(); resetConnections(); }
  const previous = new Map(hosts);
  hosts.clear();
  const peers = new Map(next.peers.map(h => [h.id, h]));
  const local = {...next.local, ...peers.get(next.local.id), online:true};
  peers.set(local.id, local);
  for (const member of next.space?.members || []) {
    if (!peers.has(member.hostId)) peers.set(member.hostId, {...member, id:member.hostId});
  }
  const order = new Set([...next.layout.placements.map(p => p.host), ...peers.keys()]);
  for (const id of order) {
    const peer = peers.get(id);
    if (!peer) continue;
    const metadata = new Map((peer.displays || []).map(d => [d.id, d]));
    const ds = next.layout.placements.filter(p => p.host === id).map(p => {
      const info = metadata.get(p.displayId);
      return {...p, id:p.displayId, name:info?.name || '', primary:info?.primary, scale:info?.scale || 1, localX:info?.localX, localY:info?.localY, savedX:p.gx, savedY:p.gy};
    });
    const old = previous.get(id);
    const savedLock = next.layout.hostLocks?.[id] ?? peer.lockArrangement ?? true;
    if (preserve && old) {
      for (const d of ds) {
        const prior = old.displays.find(p => p.id === d.id);
        if (prior && (prior.gx !== prior.savedX || prior.gy !== prior.savedY || layoutErrors.has(id))) {
          d.gx = prior.gx; d.gy = prior.gy;
        }
      }
    }
    const locked = preserve && old && (old.locked !== old.savedLock || layoutErrors.has(id)) ? old.locked : savedLock;
    const compat = peer.compat;
    hosts.set(id, {...peer, compat, online:peer.online && !compatMismatch(compat), os:osIcon(peer.os),
      displays:ds, savedLock, locked, index:hosts.size});
  }
  if (!hosts.has(selected)) selected = null;
  for (const id of layoutErrors.keys()) if (!hosts.has(id)) layoutErrors.delete(id);
  // Heartbeats can update the sidebar latency several times per second. Keep the
  // canvas DOM and keyboard focus stable unless visible monitor data changed.
  const canvasChanged = layoutChanged || next.activeHost !== snapshot?.activeHost ||
    [...hosts.values()].some(h => {
      const old = previous.get(h.id);
      return !old || old.name !== h.name || old.online !== h.online || old.inputStatus !== h.inputStatus || old.os !== h.os || old.locked !== h.locked || old.compat !== h.compat || old.index !== h.index ||
        JSON.stringify(old.displays) !== JSON.stringify(h.displays);
    }) || previous.size !== hosts.size || snapshot?.audio?.outputHost !== next.audio?.outputHost || snapshot?.audio?.state !== next.audio?.state;
  const previousSnapshot = snapshot;
  snapshot = next;
  syncLinkPolling();
  win.dataset.chrome = osChrome(local.os);
  win.dataset.view = next.space ? 'arrange' : sameSpace && win.dataset.view === 'join' ? 'join' : 'welcome';
  if (!sameSpace) {
    setTab('arrange'); hideJoinError(); hideToast(); resetJoin(); closeModal(false);
    delete win.dataset.ip; confirmMember = null; setLeaveConfirm(false);
    clearTimeout(completionTimer); completedFiles = [];
  }
  win.dataset.empty = next.space && hosts.size === 1 ? '1' : '';
  $('#ob-host').textContent = local.name;
  $('.os-local').innerHTML = ICON[osIcon(local.os)];
  // A member stops showing the code once the owner may have changed it.
  const ownerName = next.space?.members.find(m => m.hostId === next.space.ownerId)?.name;
  const codeText = next.space?.code ? formatCode(next.space.code) : next.space ? 'On ' + (ownerName || 'the owner’s computer') : '';
  for (const label of $$('.code > span')) label.textContent = codeText;
  for (const button of $$('.code .copy')) button.hidden = !!next.space && !next.space.code;
  renderCodeAdvice();
  trackLinks(); renderPeers(); renderBanners(); renderStay();
  renderTransfers();
  renderSettings();
  renderClipboardTab();
  renderUpdate(next.update);
  reportChanges(sameSpace ? previousSnapshot : null, next);
  for (const h of hosts.values()) if (compatMismatch(h.compat)) announceMismatch(h.id,h.compat);
  renderPermissions();
  if (layoutChanged && !preserve) refit();
  if (canvasChanged) renderCanvas();
  updateButtons();
}

const invoke = (...args) => window.__TAURI__.core.invoke(...args);
let eventCount = 0, refreshSequence = 0, receivedSequence = 0;
let linkPollTimer, lastLinkSample = 0, linkPollPending = false;

function syncLinkPolling() {
  const visiblePeer = !document.hidden && snapshot?.space &&
    snapshot.peers.some(p => p.online && p.id !== snapshot.local.id);
  if (visiblePeer && linkPollTimer == null) {
    lastLinkSample = eventCount;
    linkPollTimer = setInterval(pollLinkQuality, 1000);
  } else if (!visiblePeer && linkPollTimer != null) {
    clearInterval(linkPollTimer);
    linkPollTimer = null;
  }
}

// Network counters can change without a snapshot event while a peer is connected.
async function pollLinkQuality() {
  if (document.hidden) { syncLinkPolling(); return; }
  if (linkPollPending) return;
  if (lastLinkSample !== eventCount) { lastLinkSample = eventCount; return; }
  linkPollPending = true;
  try { await refresh(); }
  catch (e) { console.warn('Could not refresh link quality', e); }
  finally { linkPollPending = false; lastLinkSample = eventCount; }
}

async function refresh() {
  const before = eventCount, sequence = ++refreshSequence;
  const latest = await invoke('get_snapshot');
  if (before === eventCount && sequence > receivedSequence) {
    receivedSequence = sequence;
    receive(latest);
  }
}

function setTab(tab) {
  if (tab !== 'settings' && typeof setRecording === 'function') setRecording(null);
  closePop(); setPicker(false);
  if (win.dataset.tab === 'settings' && tab !== 'settings') { clearManualUpToDate(); hideSpacePassword(); }
  win.dataset.tab = tab;
  for (const el of $$('[role=tab]')) {
    const selected = el.id === 'tab-'+tab;
    el.setAttribute('aria-selected',selected);
    el.tabIndex = selected ? 0 : -1;
  }
  loadClips();
  if (tab === 'arrange') requestAnimationFrame(() => { if (!drag) { refit(); renderCanvas(); } });
}
const keymaps = {
  positional: ['Control', 'Option', 'Command'],
  ctrlCmdSwap: ['Command', 'Control', 'Option'],
  none: ['Control', 'Command', 'Option']
};
// "By meaning" moves the modifiers as Ctrl ⇄ Cmd does and translates shortcuts on top (shortcuts.js).
keymaps.meaning = keymaps.ctrlCmdSwap;
function renderKeymap(mode) {
  const map = $('#keymap');
  if (map.dataset.mode === mode) return;
  const keys = keymaps[mode] || keymaps.none;
  const moved = i => keys[i] === keymaps.none[i] ? '' : 'moved';
  map.replaceChildren(icon('win'), ...['Ctrl','Win','Alt'].map((key,i) => node('kbd', moved(i), key)),
    node('span'), ...keys.map((_,i) => node('i', 'ln '+moved(i))),
    icon('mac'), ...keys.map((key,i) => node('kbd', moved(i), key)));
  map.dataset.mode = mode;
}

let confirmMember = null, memberKey;
function renderMembers(space) {
  const key = JSON.stringify([space?.members, space?.ownerId, space?.isOwner, snapshot.local.id, confirmMember, [...hosts.values()].map(h => h.compat)]);
  if (key === memberKey) return;
  memberKey = key;
  const members = [...(space?.members || [])].sort((a,b) =>
    (b.hostId === space.ownerId) - (a.hostId === space.ownerId) || b.online - a.online);
  $('#member-count').textContent = members.length;
  $('#members').replaceChildren(...members.map(member => {
    const incompatible = compatMismatch(hostOf(member.hostId)?.compat);
    const row = node('div', 'row member' + (member.online && !incompatible ? '' : ' offline'));
    const name = node('span', 'nm');
    name.append(node('span', '', member.name));
    if (member.hostId === space.ownerId) name.append(node('span','badge','Owner'));
    if (member.hostId === snapshot.local.id) name.append(node('span','badge','You'));
    row.append(icon(osIcon(member.os),'os'), name);
    if (incompatible || !member.online) row.append(node('span','meta',incompatible ? 'Update needed' : 'Offline'));
    if (space.isOwner && member.hostId !== snapshot.local.id) {
      const confirming = confirmMember === member.hostId;
      const remove = node('button', 'btn '+(confirming ? 'btn-primary' : 'btn-ghost'), 'Remove');
      remove.setAttribute('aria-label', 'Remove '+member.name);
      if (confirming) {
        const cancel = node('button','btn btn-ghost','Cancel');
        cancel.onclick = () => { confirmMember = null; renderMembers(snapshot.space); };
        row.append(cancel);
      }
      remove.onclick = () => {
        if (confirming) return command(remove, 'remove_member', {hostId:member.hostId});
        confirmMember = member.hostId;
        renderMembers(snapshot.space);
        $('#members .btn-primary')?.focus();
      };
      row.append(remove);
    }
    return row;
  }));
}

function choiceValue(button, field) {
  if (field === 'modifierLayout') return button.dataset.v;
  return Number(button.dataset.v ?? button.textContent) || 0;
}
function renderSettings() {
  const {space, options} = snapshot;
  win.dataset.owner = space?.isOwner ? '1' : '0';
  $('#opt-allow').setAttribute('aria-checked', !!space?.allowJoins);
  // Joining closes by itself, so say when: a join that fails later must not be a surprise.
  $('#allow-note').textContent = space?.allowJoins ? 'Turns off after a computer joins, or in 10 minutes'
    : snapshot.codeAdvice === 'required' ? 'Create a new join code first'
    : snapshot.joinsAutoClosed === 'joined' ? 'Turned off after a computer joined'
    : snapshot.joinsAutoClosed === 'timeout' ? 'Turned off after 10 minutes' : '';
  $('#set-code').textContent = space?.code ? formatCode(space.code) : '';
  $('#code-note').textContent = snapshot.codeAdvice === 'required' ? 'The removed computer knows this code'
    : snapshot.codeAdvice === 'recommended' ? 'A new code is recommended' : '';
  $('#pw-note').textContent = space?.isOwner && !space.hasPassword ? 'Set one on a network you share with other people' : '';
  const viewable = !!(space?.isOwner && space.hasPassword);
  $('#pw-state').hidden = viewable;
  $('#pw-view').hidden = !viewable;
  if (!viewable || space.ownerId !== passwordSpace) hideSpacePassword();
  passwordSpace = space?.ownerId;
  if (!space?.members.some(m => m.hostId === confirmMember)) confirmMember = null;
  renderMembers(space);
  // Seam cannot draw over other windows on Linux yet.
  $('#cue-row').hidden = osIcon(snapshot.local.os) === 'linux';
  for (const el of $$('[data-option]')) {
    el.setAttribute('aria-checked', options[el.dataset.option]);
    el.disabled = optionsPending;
  }
  for (const group of $$('[data-choice]')) {
    const field = group.dataset.choice;
    const disabled = field === 'clipboardMaxFileMb' && !options.clipboardSync;
    group.setAttribute('aria-disabled', disabled);
    const buttons = [...group.children];
    const shown = field === 'modifierLayout' ? shownLayout(options) : options[field];
    const index = buttons.findIndex(b => choiceValue(b,field) === shown);
    buttons.forEach((b,i) => {
      b.setAttribute('aria-checked', i === index);
      b.tabIndex = i === Math.max(0,index) ? 0 : -1;
      b.disabled = optionsPending || disabled;
    });
  }
  renderKeymap(shownLayout(options));
  renderShortcuts(options);
  renderFeel(options);
  renderHotkeys();
  renderAudio();
}

let completionTimer, completedFiles = [], shownNotice, checkingNotice = false;
async function showNotice(notice) {
  if (!notice) { shownNotice = null; return; }
  if (shownNotice === notice || checkingNotice) return;
  checkingNotice = true;
  try {
    // WebView2 can report a visible document while its native tray window is hidden.
    const visible = await window.__TAURI__.window.getCurrentWindow().isVisible();
    if (!visible || snapshot.notice !== notice) return;
    shownNotice = notice;
    if (notice === 'removed') toast('Removed from space');
    if (notice === 'spaceReset') toast('Space reset', 'Create or join again');
    if (notice === 'updated') toast('Updated', snapshot?.update?.current ? 'Seam ' + snapshot.update.current : '', 'check');
    await invoke('dismiss_notice');
  } catch (e) { shownNotice = null; toast(String(e)); }
  finally { checkingNotice = false; }
}
function reportChanges(previous, next) {
  showNotice(next.notice);
  if (!previous?.space || !next.space) return;
  const owner = next.space.isOwner;
  const codeChanged = owner && previous.space.isOwner && previous.space.code !== next.space.code;
  // Removing a computer closes the space to new ones and makes a new join code. Say so, or the next join fails for no visible reason.
  if (next.joinsClosedByRemoval && !previous.joinsClosedByRemoval) {
    if (next.codeAdvice === 'required') toast('Create a new join code', 'The removed computer knows the old one. Settings, Join code');
    else toast('New join code created', 'The removed computer knew the old one. New computers are off');
  } else if (codeChanged) {
    toast('New join code', 'The old code no longer works', 'check');
  }
  const known = new Set(previous.space.members.map(m => m.hostId));
  let joined = false;
  for (const member of next.space.members) {
    if (!known.has(member.hostId)) { joined = true; toast(member.name+' joined', owner && next.joinsAutoClosed === 'joined' ? 'New computers are off again' : '', osIcon(member.os)); }
  }
  // Joining turned itself off. After a join the "joined" toast says it; otherwise say it here.
  if (owner && next.joinsAutoClosed && next.joinsAutoClosed !== previous.joinsAutoClosed && !joined) {
    toast('New computers are off again', next.joinsAutoClosed === 'timeout' ? 'Nothing joined for 10 minutes. Turn it on to add a computer' : 'Turn it on to add another computer');
  }
  const states = new Map(previous.transfers.map(t => [t.id,t.state]));
  for (const t of next.transfers) {
    if (states.get(t.id) === t.state) continue;
    if (t.state === 'failed') toast(t.name, 'Failed');
    if (t.state === 'done') {
      completedFiles.push(t.name);
      toast(completedFiles.length === 1 ? t.name : completedFiles.length+' files', 'Ready to paste', 'check');
      clearTimeout(completionTimer);
      completionTimer = setTimeout(() => { completedFiles = []; }, 1000);
    }
  }
}

const fmtSize = b => b < 1e6 ? (b ? Math.max(1, Math.round(b / 1e3)) : 0)+' KB' : (b / 1e6).toFixed(b < 1e7 ? 1 : 0)+' MB';
function renderTransfers() {
  const transfers = snapshot.transfers || [];
  const labels = {offered:'Waiting for paste', queued:'—', done:'Done', failed:'Failed', cancelled:'Cancelled', sourceOffline:'Source offline'};
  const pending = t => ['offered','queued','active'].includes(t.state);
  const list = transfers.filter(pending);
  const visible = [...list, ...transfers.filter(t => !pending(t))];
  win.dataset.xfer = visible.length ? '1' : '';
  $('#cancel-transfers').hidden = !list.length;
  $('#xfer-count').textContent = list.length > 1 ? list.length : '';
  const ul = $('#xfers');
  const rows = new Map([...ul.children].map(row => [row.dataset.id,row]));
  visible.forEach((t,i) => {
    const row = rows.get(t.id) || node('li','xfer');
    rows.delete(t.id);
    if (!row.children.length) {
      row.dataset.id = t.id;
      const bar = node('span','bar');
      bar.append(node('i'));
      row.append(icon(t.direction === 'in' ? 'down' : 'up', 'os'), node('span','nm'), node('span','meta'), bar);
      const cancel = node('button', 'btn btn-ghost icon-btn', '×');
      cancel.type = 'button';
      cancel.onclick = () => command(cancel, 'cancel_transfer', {id: t.id});
      row.append(cancel);
    }
    const p = t.total ? Math.min(100, Math.round(100*t.bytes/t.total)) : 0;
    row.classList.toggle('queued', t.state === 'queued');
    row.title = (t.direction === 'in' ? 'From ' : 'To ')+(hostOf(t.peer)?.name || t.peer)+' · '+fmtSize(t.bytes)+' / '+fmtSize(t.total);
    row.children[1].textContent = t.name;
    row.children[2].textContent = labels[t.state] || p+'%';
    row.style.setProperty('--p',p+'%');
    const terminal = !pending(t);
    row.lastElementChild.hidden = terminal;
    row.lastElementChild.setAttribute('aria-label', 'Cancel transfer of '+t.name);
    row.children[3].hidden = terminal || t.state === 'offered';
    if (ul.children[i] !== row) ul.insertBefore(row,ul.children[i] || null);
  });
  for (const row of rows.values()) row.remove();
}
async function setOption(field, value) {
  if (optionsPending || audioPending) return;
  optionsPending = true; renderSettings();
  const patch = field === 'modifierLayout' ? layoutPatch(value) : {[field]:value};
  try { await invoke('set_options',{options:{...snapshot.options,...patch}}); await refresh(); }
  catch (e) { toast(String(e)); }
  finally { optionsPending = false; renderSettings(); }
}
let permGrantClicked = false;
const MAC_PERM_HINT = $('#perm-hint').textContent;
// Linux has no permissions to grant in a settings window. What the session can and cannot do is
// decided by the kind of session, and the engine explains it in `permissions.note`.
function renderLinuxSession(p) {
  const captureInactive = p.captureActive === false;
  const controls = p.inputMonitoring && !captureInactive;
  const showBanner = !p.accessibility || !controls || !!p.note;
  win.dataset.banner = showBanner ? 'perm' : '';
  $('.banner .ttl').textContent = 'This session';
  const chips = [['Can be controlled', p.accessibility], ['Controls other computers', controls]].map(([label, ok]) => {
    const chip = node('span', 'chip ' + (ok ? 'ok' : 'missing'));
    chip.append(node('span', 'perm-dot'), label);
    return chip;
  });
  $('.perm-list').replaceChildren(...chips);
  $('#perm-ax').hidden = $('#perm-im').hidden = true;
  // Capture that could start but did not: a restart tries again.
  $('#perm-restart').hidden = !(p.inputMonitoring && captureInactive);
  $('#perm-hint').textContent = p.note || '';
  $('#perm-hint').hidden = !p.note;
}
function renderPermissions() {
  const p = snapshot.permissions;
  if (osIcon(snapshot.local.os) === 'linux') return renderLinuxSession(p);
  const missingAny = !p.accessibility || !p.inputMonitoring;
  const needsRestart = !!p.needsRestart;
  const captureInactive = p.captureActive === false;
  const showBanner = win.dataset.chrome === 'mac' && (missingAny || needsRestart || captureInactive);
  win.dataset.banner = showBanner ? 'perm' : '';
  if (!showBanner) permGrantClicked = false;
  $('.banner .ttl').textContent = 'Permissions';
  $('#perm-hint').textContent = MAC_PERM_HINT;
  $('#perm-hint').hidden = false;

  const chips = [['Accessibility', p.accessibility], ['Input Monitoring', p.inputMonitoring]].map(([label, ok]) => {
    const chip = node('span', 'chip ' + (ok ? 'ok' : 'missing'));
    chip.append(node('span', 'perm-dot'), label);
    return chip;
  });
  $('.perm-list').replaceChildren(...chips);

  const axBtn = $('#perm-ax');
  const imBtn = $('#perm-im');
  const restartBtn = $('#perm-restart');
  if (axBtn) {
    axBtn.hidden = p.accessibility && !needsRestart;
    axBtn.className = 'btn ' + (!p.accessibility && !needsRestart ? 'btn-primary' : 'btn-secondary');
  }
  if (imBtn) {
    imBtn.hidden = p.inputMonitoring && !needsRestart;
    imBtn.className = 'btn ' + (!p.inputMonitoring && p.accessibility && !needsRestart ? 'btn-primary' : 'btn-secondary');
  }
  if (restartBtn) {
    restartBtn.hidden = !(needsRestart || permGrantClicked || captureInactive);
  }
}

let toastTimer, toastUntil, toastRemaining;
function hideToast() { clearTimeout(toastTimer); win.dataset.toast = ''; }
function resumeToast() {
  clearTimeout(toastTimer);
  toastUntil = performance.now() + toastRemaining;
  toastTimer = setTimeout(hideToast,toastRemaining);
}
function toast(message, detail = '', os = null) {
  $('.t1').textContent = message;
  $('.t2').textContent = detail;
  $('.os-toast').replaceChildren(icon(os || 'info', os ? '' : 't-ico'));
  win.dataset.toast = '1'; toastRemaining = 4000;
  clearTimeout(toastTimer);
  if (!$('.toast').matches(':hover')) resumeToast();
}
$('.toast').onmouseenter = () => {
  clearTimeout(toastTimer);
  toastRemaining = Math.max(0,toastUntil - performance.now()) || 4000;
};
$('.toast').onmouseleave = resumeToast;
$('#toast-x').onclick = hideToast;

const input = $('#code-input');
const joinButton = $('#ob-join-go');
const rawCode = value => value.toUpperCase().replace(/[^A-Z0-9]/g,'').slice(0,10);
function formatCode(value) {
  const raw = rawCode(value);
  return [raw.slice(0,4),raw.slice(4,8),raw.slice(8)].filter(Boolean).join('-');
}
const passwordInput = $('#join-pw'), addressInput = $('#join-ip');
const joinMessages = new Map([
  ['versionMismatch', 'This space runs an older Seam. Update Seam on all computers.'],
  ['versionMismatch:remoteNewer', 'This computer runs an older Seam. Update Seam on all computers.'],
  // A computer on this network advertises the typed code and rejected the join.
  ['wrongPassword', 'Wrong password. Check it and try again.'],
  ['wrongPassword:empty', 'This space has a password. Enter it and try again.'],
  // Over a typed address the code does not pick the space, so the two cannot be told apart.
  ['wrongCredentials', 'Wrong code or password. Check both and try again.'],
  ['spaceNotFound', 'No space found with this code. Check the code, and that the computer that created it is on and on this network.'],
  ['joinsClosed', 'This space is closed to new computers. Turn on “Allow new computers” on the computer that created it.'],
  ['removed', 'This computer was removed from the space. Turn on “Allow new computers” on the computer that created it, then join again.'],
  ['spaceFull', 'This space is full. Remove a computer on the computer that created it, then join again.'],
  ['tooManyAttempts', 'Too many wrong attempts. Wait a minute, then try again.'],
  ['ownerOffline', 'Join through the computer that created the space. It must be on.'],
  ['ownerOffline:address', "That computer didn't accept the join. Use the address of the computer that created the space. After wrong attempts, wait a minute."],
  ['unreachable', "Found the space, but it didn't answer. Check the firewall on the computer that created it."],
  ['unreachable:address', "Can't reach that address. Check it, and that Seam is running there."],
  ["Can't reach address", "Can't find that address. Check it and try again."]
]);
// Which fields each failure points at. The first one gets the focus.
const joinFields = new Map([
  ['wrongPassword', [passwordInput]], ['wrongPassword:empty', [passwordInput]],
  ['wrongCredentials', [input,passwordInput]], ['spaceNotFound', [input]],
  ['ownerOffline:address', [addressInput]], ['unreachable:address', [addressInput]],
  ["Can't reach address", [addressInput]]
]);
function hideJoinError() {
  for (const el of [input,passwordInput,addressInput]) { el.classList.remove('error'); el.removeAttribute('aria-invalid'); }
  $('#ob-joinbox').classList.remove('has-error');
}
// `attempt` is what was sent: the password and whether an address was typed.
function joinError(code, attempt = {}) {
  let key = String(code || '').trim();
  if (key === 'wrongPassword' && !attempt.password) key = 'wrongPassword:empty';
  if (attempt.byAddress && joinMessages.has(key+':address')) key += ':address';
  const message = joinMessages.get(key) || key || 'Could not join space';
  $('#ob-joinbox .err').classList.toggle('wrap', message.length > 40);
  const fields = joinFields.get(key) || [];
  for (const el of fields) { el.classList.add('error'); el.setAttribute('aria-invalid','true'); }
  $('#join-err').textContent = message;
  $('#ob-joinbox').classList.add('has-error');
  return fields[0];
}
function resetJoin() {
  input.value = passwordInput.value = addressInput.value = '';
  addressInput.hidden = true;
  $('#join-ip-open').setAttribute('aria-expanded','false');
  setPasswordVisibility(passwordInput, false);
  hideJoinError();
  joinButton.disabled = true;
}
function validateJoin() {
  joinButton.disabled = rawCode(input.value).length !== 10 || (!addressInput.hidden && !addressInput.value.trim());
}
input.oninput = () => {
  const cursor = rawCode(input.value.slice(0,input.selectionStart)).length;
  input.value = formatCode(input.value);
  const pos = cursor + Number(cursor > 4) + Number(cursor > 8);
  input.setSelectionRange(pos,pos);
  hideJoinError(); validateJoin();
};
passwordInput.oninput = addressInput.oninput = () => { hideJoinError(); validateJoin(); };
$('#join-ip-open').onclick = () => {
  addressInput.hidden = !addressInput.hidden;
  $('#join-ip-open').setAttribute('aria-expanded',!addressInput.hidden);
  hideJoinError(); validateJoin();
  if (!addressInput.hidden) addressInput.focus();
};
// While a join runs, every control is off except Back, which turns into Cancel.
let joining = false;
const backButton = $('#ob-back');
async function join() {
  if (joinButton.disabled || joining) return;
  joining = true;
  const controls = [...$('#ob-joinbox').querySelectorAll('input,button')].filter(el => el !== backButton);
  const attempt = {password:passwordInput.value, byAddress:!addressInput.hidden};
  controls.forEach(el => el.disabled = true);
  backButton.textContent = 'Cancel';
  hideJoinError(); joinButton.prepend(node('span','spinner'));
  let focus = input;
  try {
    await invoke('join_space',{code:input.value,password:attempt.password || null,
      addr:attempt.byAddress ? addressInput.value.trim() : null});
    await refresh();
  } catch (e) { if (String(e) !== 'cancelled') focus = joinError(String(e),attempt) || input; }
  finally {
    joining = false;
    backButton.textContent = 'Back';
    controls.forEach(el => el.disabled = false);
    joinButton.querySelector('.spinner')?.remove();
    validateJoin();
    if (win.dataset.view === 'join') { focus.focus(); if (focus !== input) focus.select(); }
  }
}
$('#ob-join').onclick = () => {
  resetJoin(); hideJoinError(); win.dataset.view = 'join'; input.focus();
};
backButton.onclick = () => {
  if (joining) { invoke('cancel_join').catch(() => {}); return; }
  resetJoin(); win.dataset.view = 'welcome'; $('#ob-join').focus();
};
joinButton.onclick = join;

function setPasswordVisibility(el, visible) {
  el.type = visible ? 'text' : 'password';
  const eye = el.nextElementSibling;
  eye.setAttribute('aria-label',visible ? 'Hide password' : 'Show password');
  eye.setAttribute('aria-pressed',visible);
}
for (const eye of $$('.eye')) {
  eye.innerHTML = ICON.eye;
  const el = eye.previousElementSibling;
  eye.onclick = () => setPasswordVisibility(el,el.type === 'password');
}
// The owner's view of the current password. It is fetched only when asked for, kept only while
// shown, and hidden again after a while, on leaving Settings and when the window is hidden.
let shownPassword = null, passwordSpace, passwordTimer;
const passwordDots = '••••••••';
function hideSpacePassword() {
  clearTimeout(passwordTimer);
  shownPassword = null;
  $('#pw-value').textContent = passwordDots;
  $('#pw-view').classList.remove('shown');
  $('#pw-show').setAttribute('aria-pressed','false');
  $('#pw-show').setAttribute('aria-label','Show password');
}
async function currentSpacePassword() {
  const password = shownPassword ?? await invoke('get_space_password');
  if (password == null) toast("Password isn't saved on this computer", 'Set it again with Change to see it here');
  return password;
}
$('#pw-show').innerHTML = ICON.eye;
$('#pw-copy').innerHTML = ICON.copy;
$('#pw-show').onclick = async () => {
  if (shownPassword != null) return hideSpacePassword();
  try {
    const password = await currentSpacePassword();
    if (password == null || win.dataset.tab !== 'settings') return;
    shownPassword = password;
    $('#pw-value').textContent = password;
    $('#pw-view').classList.add('shown');
    $('#pw-show').setAttribute('aria-pressed','true');
    $('#pw-show').setAttribute('aria-label','Hide password');
    clearTimeout(passwordTimer);
    passwordTimer = setTimeout(hideSpacePassword, 30000);
  } catch (e) { toast(String(e)); }
};
let passwordCopyTimer;
$('#pw-copy').onclick = async () => {
  const button = $('#pw-copy');
  try {
    const password = await currentSpacePassword();
    if (password == null) return;
    await navigator.clipboard.writeText(password);
    button.innerHTML = ICON.check; button.style.color = 'var(--text-1)';
    clearTimeout(passwordCopyTimer);
    passwordCopyTimer = setTimeout(() => { button.innerHTML = ICON.copy; button.style.color = ''; },1400);
  } catch (e) { toast(String(e)); }
};
document.addEventListener('visibilitychange', () => { if (document.hidden) hideSpacePassword(); });

let modalOpener, modalBusy = false;
const modalName = $('#m-name'), modalPassword = $('#m-pw'), modalToggle = $('#m-pw-toggle');
const modalPwOn = () => modalToggle.getAttribute('aria-checked') === 'true';
function validateModal() {
  $('#m-ok').disabled = modalBusy || (win.dataset.modal === 'create' && !modalName.value.trim()) ||
    (modalPwOn() && !modalPassword.value);
}
function toggleModalPassword(on) {
  modalToggle.setAttribute('aria-checked',on);
  $('#modal').classList.toggle('pw-on',on);
  if (!on) { modalPassword.value = ''; setPasswordVisibility(modalPassword,false); }
  validateModal();
}
function openModal(type, opener) {
  closeUpdatePopover(false);
  modalOpener = opener;
  win.dataset.modal = type;
  for (const el of $$('.titlebar,.banner,.app,.onboarding')) el.inert = true;
  modalName.value = snapshot.local.name;
  modalPassword.value = '';
  setPasswordVisibility(modalPassword,false);
  toggleModalPassword(type === 'password' && !!snapshot?.space?.hasPassword);
  // The beta question opens on Cancel, so Enter or Space pressed by habit changes nothing.
  (type === 'beta' ? $('#m-cancel') : type === 'create' ? modalName : modalPwOn() ? modalPassword : modalToggle).focus();
}
function closeModal(restoreFocus = true) {
  if (!win.hasAttribute('data-modal')) return;
  delete win.dataset.modal;
  for (const el of $$('.titlebar,.banner,.app,.onboarding')) el.inert = false;
  modalPassword.value = '';
  if (restoreFocus) modalOpener?.focus();
}
$('#m-cancel').onclick = () => closeModal();
modalToggle.onclick = () => {
  toggleModalPassword(!modalPwOn());
  if (modalPwOn()) modalPassword.focus();
};
modalName.oninput = modalPassword.oninput = validateModal;
$('#m-ok').onclick = async () => {
  if ($('#m-ok').disabled) return;
  const create = win.dataset.modal === 'create', beta = win.dataset.modal === 'beta';
  const password = modalPwOn() ? modalPassword.value : null;
  modalBusy = true;
  const controls = [...$('#modal').querySelectorAll('input,button')];
  controls.forEach(el => el.disabled = true);
  try {
    // Only this confirmed click saves the Beta channel.
    if (beta) { await applyChannel('beta'); closeModal(); }
    else {
      await invoke(create ? 'create_space' : 'change_password',create ? {name:modalName.value.trim(),password} : {password});
      hideSpacePassword();
      closeModal(!create); await refresh();
    }
  } catch(e) { toast(String(e)); }
  finally { modalBusy = false; controls.forEach(el => el.disabled = false); validateModal(); }
};
$('#ob-create').onclick = e => openModal('create',e.currentTarget);
$('#pw-change').onclick = e => openModal('password',e.currentTarget);
$('#opt-allow').onclick = e => command(e.currentTarget,'set_allow_joins',{allow:!snapshot.space.allowJoins});
// A new code keeps the password and every computer that is already in the space.
$('#code-new').onclick = e => command(e.currentTarget,'new_join_code');
// Owner only: the code was made by a version that exposed it, or a removed computer knows it.
function renderCodeAdvice() {
  const el = $('#code-advice'), advice = snapshot.space?.isOwner ? snapshot.codeAdvice : null;
  if (!advice) { el.replaceChildren(); el.dataset.advice = ''; return; }
  if (el.dataset.advice === advice) return;
  el.dataset.advice = advice;
  const banner = node('div','network-banner'), copy = node('div','btxt'), create = node('button','btn btn-secondary','Create new code');
  banner.setAttribute('role','status');
  copy.append(...(advice === 'required'
    ? [node('span','ttl','Create a new join code'), node('span','sub','The removed computer knows the old one. New computers stay off until then.')]
    : [node('span','ttl','A new join code is recommended'), node('span','sub','Older versions of Seam did not protect the code well enough on shared networks. Computers already in the space stay connected.')]));
  create.onclick = () => command(create,'new_join_code');
  banner.append(icon('info'),copy,create);
  if (advice === 'recommended') {
    const dismiss = node('button','icon-btn');
    dismiss.setAttribute('aria-label','Dismiss'); dismiss.innerHTML = ICON.close;
    dismiss.onclick = () => command(dismiss,'dismiss_code_advice');
    banner.append(dismiss);
  }
  el.replaceChildren(banner);
}

const manualIP = $('#ip-input'), connectButton = $('#ip-go');
$('#ip-open').onclick = () => {
  win.dataset.ip = 'open'; manualIP.value = ''; connectButton.disabled = true; manualIP.focus();
  requestAnimationFrame(() => { if (!drag) { refit(); renderCanvas(); } });
};
manualIP.oninput = () => { win.dataset.ip = 'open'; connectButton.disabled = !manualIP.value.trim(); };
$('#ip-form').onsubmit = async e => {
  e.preventDefault();
  if (connectButton.disabled) return;
  connectButton.disabled = manualIP.disabled = true; connectButton.prepend(node('span','spinner'));
  try { await invoke('connect_manual',{addr:manualIP.value.trim()}); delete win.dataset.ip; await refresh(); }
  catch (e) {
    if (String(e).startsWith('versionMismatch')) delete win.dataset.ip;
    else { $('.ip .err .msg').textContent = String(e) || "Can't reach address"; win.dataset.ip = 'error'; }
  }
  finally {
    connectButton.querySelector('.spinner')?.remove();
    manualIP.disabled = false;
    connectButton.disabled = !manualIP.value.trim();
    if (win.dataset.ip === 'error') manualIP.focus();
  }
};

async function command(button, name, args) {
  button.disabled = true;
  try { await invoke(name,args); await refresh(); }
  catch (e) { toast(String(e)); }
  finally { button.disabled = false; }
}
// Leaving takes two clicks, like Remove. The second one must follow within a few seconds.
let leaveConfirm = false, leaveTimer;
function setLeaveConfirm(on) {
  const button = $('#leave');
  leaveConfirm = on; clearTimeout(leaveTimer);
  button.classList.toggle('btn-primary', on);
  button.classList.toggle('btn-ghost', !on);
  button.lastChild.textContent = on ? ' Confirm leave' : ' Leave space';
  if (on) leaveTimer = setTimeout(() => setLeaveConfirm(false), 6000);
}
$('#leave').onclick = e => {
  if (leaveConfirm) { setLeaveConfirm(false); return command(e.currentTarget,'leave_space'); }
  setLeaveConfirm(true);
  if (snapshot?.space?.isOwner) toast('Close this space for everyone?', 'Click again to confirm');
  else toast('Leave this space?', 'Click again to confirm');
};
$('#leave').onblur = () => setLeaveConfirm(false);
$('#cancel-transfers').onclick = e => command(e.currentTarget,'cancel_transfer',{id:null});
$('#perm-ax').onclick = e => {
  permGrantClicked = true;
  renderPermissions();
  return command(e.currentTarget, 'request_permission', {kind: 'accessibility'});
};
$('#perm-im').onclick = e => {
  permGrantClicked = true;
  renderPermissions();
  return command(e.currentTarget, 'request_permission', {kind: 'inputMonitoring'});
};
$('#perm-restart').onclick = e => command(e.currentTarget, 'relaunch_app');

for (const button of $$('.copy')) {
  let timer;
  button.innerHTML = ICON.copy;
  button.onclick = async () => {
    if (!snapshot?.space?.code) return;
    try {
      await navigator.clipboard.writeText(formatCode(snapshot.space.code));
      button.innerHTML = ICON.check; button.style.color = 'var(--text-1)';
      clearTimeout(timer);
      timer = setTimeout(() => { button.innerHTML = ICON.copy; button.style.color = ''; },1400);
    } catch (e) { toast(String(e)); }
  };
}
for (const el of $$('[role=tab]')) el.onclick = () => setTab(el.getAttribute('aria-controls'));
for (const el of $$('[data-option]')) el.onclick = () => setOption(el.dataset.option, !snapshot.options[el.dataset.option]);
for (const group of $$('[data-choice]')) {
  const field = group.dataset.choice;
  for (const el of group.children) el.onclick = () => setOption(field, choiceValue(el,field));
}
for (const seg of $$('.seg')) {
  seg.onkeydown = e => {
    const step = {ArrowLeft:-1,ArrowRight:1}[e.key];
    if (!step) return;
    const buttons = [...seg.querySelectorAll('button:not([hidden])')];
    const next = buttons[(buttons.indexOf(e.target)+step+buttons.length)%buttons.length];
    e.preventDefault(); next.focus(); next.click();
  };
}
document.addEventListener('keydown',e => {
  if (win.dataset.modal) {
    if (e.key === 'Escape' && !modalBusy) { e.preventDefault(); closeModal(); }
    if (e.key === 'Enter' && e.target.tagName === 'INPUT') { e.preventDefault(); $('#m-ok').click(); }
    if (e.key === 'Tab') {
      const fields = [...$('#modal').querySelectorAll('input,button')].filter(el => el.offsetWidth && !el.disabled);
      const first = fields[0], last = fields.at(-1);
      if (e.shiftKey && e.target === first) { e.preventDefault(); last.focus(); }
      if (!e.shiftKey && e.target === last) { e.preventDefault(); first.focus(); }
    }
    return;
  }
  if (e.key === 'Escape' && isUpdatePopoverOpen()) { e.preventDefault(); closeUpdatePopover(true); return; }
  if (e.key === 'Escape' && win.dataset.ip && !manualIP.disabled) {
    delete win.dataset.ip; $('#ip-open').focus();
    requestAnimationFrame(() => { if (!drag) { refit(); renderCanvas(); } });
    return;
  }
  if (e.key === 'Escape' && drag) { e.preventDefault(); drag.cancel(); return; }
  if (win.dataset.view === 'join') {
    // Escape goes back, or cancels a join that is still running.
    if (e.key === 'Escape') backButton.click();
    if (!joining && e.key === 'Enter' && [input,passwordInput,addressInput].includes(e.target)) { e.preventDefault(); join(); }
  }
  // In a text field Ctrl+Z and Ctrl+S belong to the field, for example "Connect by IP".
  const typing = ['INPUT','TEXTAREA'].includes(e.target.tagName);
  if (win.dataset.view === 'arrange' && win.dataset.tab === 'arrange' && (e.ctrlKey || e.metaKey) && !typing) {
    if (e.key.toLowerCase() === 's') { e.preventDefault(); apply(); }
    if (e.key.toLowerCase() === 'z') { e.preventDefault(); revert(); }
  }
});
new ResizeObserver(() => { if (!drag && snapshot) { refit(); renderCanvas(); } }).observe(canvas);
async function start() {
  wireArrange(); wireAudio(); wireUpdate(); wireDiagnostics();
  const {event, window:desktop} = window.__TAURI__;
  const shell = desktop.getCurrentWindow();
  const actions = [() => shell.minimize(), () => shell.toggleMaximize(), () => shell.close()];
  $$('.wincontrols button').forEach((button,i) => button.onclick = () => actions[i]().catch(e => toast(String(e))));
  await event.listen('snapshot', ({payload}) => { eventCount++; receive(payload); });
  await event.listen('seam-window-shown', () => {
    setClipWindowHidden(false);
    refresh().catch(e => toast(String(e)));
  });
  await event.listen('seam-window-hidden', () => setClipWindowHidden(true));
  await event.listen('seam-update-open', () => {
    refresh().then(() => openUpdatePopover(null)).catch(e => toast(String(e)));
  });
  await event.listen('layout-apply-error', ({payload}) => layoutError(payload));
  await event.listen('protocol-version-mismatch', ({payload}) => protocolMismatch(payload));
  await event.listen('hotkey-cue', ({payload}) => showCue(payload));
  await event.listen('clipboard-history', loadClips);
  await event.listen('clipboard-history-open', () => openClipboard().catch(e => toast(String(e))));
  await event.listen('engine-error', ({payload}) => {
    if (!isReportedError(String(payload))) toast(String(payload));
  });
  window.addEventListener('focus', () => refresh().catch(e => toast(String(e))));
  document.addEventListener('visibilitychange', syncLinkPolling);
  await refresh();
}
document.addEventListener('DOMContentLoaded', () => start().catch(e => toast(String(e))));
