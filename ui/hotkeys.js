// Jump hotkeys and "Stay here": the Hotkeys group in Settings, the banner in Arrange and
// the short messages when a hotkey cannot do what it was asked.

// The defaults, to know which rows differ from them. The engine owns them
// (`Hotkeys::default` in seam-core, pinned there by a test with these same strings).
const hotkeyDefault = action => 'Ctrl+Alt+Shift+' + (
  action.startsWith('jump') ? 'Digit' + action.slice(4)
  : {next:'BracketRight', previous:'BracketLeft', back:'Backquote', stay:'Digit0', clipboard:'Backslash'}[action]);
const modifierLabels = {
  win:{Ctrl:'Ctrl', Alt:'Alt', Shift:'Shift', Meta:'Win'},
  mac:{Ctrl:'⌃', Alt:'⌥', Shift:'⇧', Meta:'⌘'},
};
const keyLabels = {
  Backquote:'`', Minus:'-', Equal:'=', BracketLeft:'[', BracketRight:']', Backslash:'\\', Semicolon:';', Quote:'\'',
  Comma:',', Period:'.', Slash:'/', IntlBackslash:'\\', Escape:'Esc', Backspace:'⌫', Delete:'Del', Insert:'Ins',
  ArrowLeft:'←', ArrowRight:'→', ArrowUp:'↑', ArrowDown:'↓', PageUp:'PgUp', PageDown:'PgDn', PrintScreen:'PrtSc',
  ScrollLock:'ScrLk', NumpadAdd:'Num +', NumpadSubtract:'Num -', NumpadMultiply:'Num *', NumpadDivide:'Num /',
  NumpadDecimal:'Num .', NumpadEnter:'Num Enter',
};
function keyLabel(code) {
  if (/^Key[A-Z]$/.test(code)) return code.slice(3);
  if (/^Digit\d$/.test(code)) return code.slice(5);
  if (/^Numpad\d$/.test(code)) return 'Num ' + code.slice(6);
  return keyLabels[code] || code;
}
function chordKeys(chord) {
  const parts = chord.split('+'), labels = modifierLabels[win.dataset.chrome] || modifierLabels.win;
  const keys = node('span','keys');
  parts.forEach((part,i) => keys.append(node('kbd','',i === parts.length - 1 ? keyLabel(part) : labels[part] || part)));
  return keys;
}
const hostName = id => hostOf(id)?.name || 'that computer';
function hotkeyTitle(action) {
  if (action.startsWith('jump')) return 'Go to ' + hostName(snapshot.jumpOrder?.[action.slice(4) - 1]);
  return {next:'Next computer', previous:'Previous computer', back:'Back to the last computer', stay:'Stay here', clipboard:'Clipboard history'}[action];
}
function hotkeyValue(action) {
  const all = snapshot.options.hotkeys || {};
  return (action.startsWith('jump') ? all.jump?.[action.slice(4) - 1] : all[action]) || '';
}

// One row at a time waits for a new combination. While it does, Seam fires no hotkey, so
// that this page sees the keys, also the ones that are hotkeys now.
let recording = null, recordError = '', recordHeld = '';
function setRecording(action) {
  if (recording === action) return;
  recording = action; recordError = ''; recordHeld = '';
  invoke('record_hotkeys',{recording:!!action}).catch(() => {});
  renderHotkeys();
}
function hotkeyError(code) {
  const text = String(code);
  if (text.startsWith('hotkey:inUse:')) return 'Already used for “' + hotkeyTitle(text.slice('hotkey:inUse:'.length)) + '”';
  if (text === 'hotkey:needsModifier') return win.dataset.chrome === 'mac' ? 'Add ⌃, ⌥ or ⌘' : 'Add Ctrl, Alt or Win';
  if (text === 'hotkey:reserved') return 'That one is taken by the system or by Emergency release';
  if (text === 'hotkey:unknown') return 'That key can’t be used';
  return text;
}
async function changeHotkey(action, chord) {
  try {
    await invoke('set_hotkey',{action, chord});
    setRecording(null);
    await refresh();
  } catch (e) {
    if (recording !== action) { toast(hotkeyError(e)); return; }
    recordError = hotkeyError(e); recordHeld = '';
    renderHotkeys();
  }
}
function renderHotkeys() {
  const group = $('#hotkeys-group'), list = $('#hotkeys');
  if (!snapshot?.space) return;
  const order = (snapshot.jumpOrder || []).slice(0,9);
  const actions = [...order.map((_,i) => 'jump' + (i + 1)), ...(order.length > 1 ? ['next','previous','back'] : []), 'stay', 'clipboard'];
  if (recording && !actions.includes(recording)) setRecording(null);
  let changed = false;
  const rows = actions.map(action => {
    const row = node('div','row hk'), label = node('span','lbl',hotkeyTitle(action)), value = hotkeyValue(action);
    if (action.startsWith('jump')) {
      const id = order[action.slice(4) - 1], local = id === snapshot.local.id;
      label.append(node('small','','Computer ' + action.slice(4) + (local ? ', this one' : '')));
    } else if (action === 'stay') {
      label.append(node('small','','Turns the switch above on or off'));
    } else if (action === 'clipboard') {
      label.append(node('small','',snapshot.options.clipboardHistory ? 'Opens the list on the computer the pointer is on'
        : 'Works once Clipboard history is turned on below'));
    }
    if (value !== hotkeyDefault(action)) changed = true;
    const set = node('button','hk-set');
    set.type = 'button';
    set.setAttribute('aria-label',hotkeyTitle(action) + ': ' + (value ? value.replaceAll('+',' ') : 'not set') + '. Change');
    if (recording === action) {
      row.classList.add('rec');
      set.append(node('span','hk-hint',recordHeld || 'Press the new shortcut'));
      if (recordError) label.append(node('small','hk-err',recordError));
      else label.append(node('small','','Esc cancels'));
    } else if (value) set.append(chordKeys(value));
    else set.append(node('span','hk-hint','Not set'));
    set.onclick = () => setRecording(recording === action ? null : action);
    row.append(label,set);
    const clear = node('button','icon-btn');
    clear.type = 'button'; clear.innerHTML = ICON.close;
    clear.setAttribute('aria-label','Remove the shortcut for ' + hotkeyTitle(action));
    clear.title = 'Remove';
    clear.style.visibility = value && recording !== action ? '' : 'hidden';
    clear.onclick = () => changeHotkey(action,null);
    row.append(clear);
    return row;
  });
  // Rebuilding the rows moves the keyboard focus: keep it on the row that is being changed.
  const focused = recording && list.contains(document.activeElement);
  list.replaceChildren(...rows);
  if (focused) list.querySelector('.rec .hk-set')?.focus();
  $('#hk-reset').hidden = !changed;
  group.hidden = false;
}
$('#hk-reset').onclick = async e => {
  setRecording(null);
  await command(e.currentTarget,'reset_hotkey',{action:null});
};
// Capture phase: while a row records, no other handler of the page sees the keys.
document.addEventListener('keydown',e => {
  if (!recording) return;
  e.preventDefault(); e.stopPropagation();
  if (e.repeat) return;
  const mods = [['Ctrl',e.ctrlKey],['Alt',e.altKey],['Shift',e.shiftKey],['Meta',e.metaKey]].filter(m => m[1]).map(m => m[0]);
  if (['Control','Alt','Shift','Meta','AltGraph','OS'].includes(e.key)) {
    const labels = modifierLabels[win.dataset.chrome] || modifierLabels.win;
    recordHeld = mods.map(m => labels[m]).join(' + ') + (mods.length ? ' + …' : '');
    recordError = ''; renderHotkeys();
    return;
  }
  if (e.key === 'Escape' && !mods.length) { setRecording(null); return; }
  if (e.getModifierState?.('AltGraph')) {
    recordError = 'AltGr types characters, so Seam leaves it alone. Use the left Alt.'; recordHeld = '';
    renderHotkeys();
    return;
  }
  changeHotkey(recording,[...mods,e.code].join('+'));
},true);
document.addEventListener('keyup',e => {
  if (!recording || !recordHeld) return;
  if (!e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey) { recordHeld = ''; renderHotkeys(); }
},true);
// Recording never outlives the moment: another window, another tab or a click elsewhere ends it.
window.addEventListener('blur',() => setRecording(null));
document.addEventListener('visibilitychange',() => { if (document.hidden) setRecording(null); });
document.addEventListener('pointerdown',e => { if (recording && !e.target.closest('.row.hk.rec')) setRecording(null); },true);

// "Stay here": the pointer is kept on the computer it is on.
function renderStay() {
  const el = $('#stay-banner'), stay = snapshot.space ? snapshot.stay : null;
  const toggle = $('#opt-stay');
  toggle.setAttribute('aria-checked',!!stay);
  const active = hostOf(snapshot.activeHost);
  $('#stay-lbl').textContent = 'Stay on ' + (active?.name || 'this computer');
  toggle.setAttribute('aria-label',$('#stay-lbl').textContent);
  toggle.disabled = !stay && hosts.size < 2;
  const key = stay ? stay.host + '/' + (hostOf(stay.host)?.name || '') + '/' + !!stay.auto : '';
  if (el.dataset.stay === key) return;
  el.dataset.stay = key;
  if (!stay) { el.replaceChildren(); return; }
  const banner = node('div','network-banner'), copy = node('div','btxt'), off = node('button','btn btn-secondary','Let it cross');
  banner.setAttribute('role','status');
  copy.append(node('span','ttl','The pointer stays on ' + hostName(stay.host)),
    node('span','sub',stay.auto ? 'A full-screen app is in front. Screen edges are off until it closes.'
      : 'Screen edges are off. Jump keys still go to other computers.'));
  off.onclick = () => stayCommand(off,false);
  banner.append(icon('lock'),copy,off);
  el.replaceChildren(banner);
}
async function stayCommand(button, on) {
  button.disabled = true;
  try { await invoke('set_stay',{on}); await refresh(); }
  catch (e) { showCue({code:String(e), hostId:snapshot.activeHost}); }
  finally { button.disabled = false; }
}
$('#opt-stay').onclick = e => stayCommand(e.currentTarget,e.currentTarget.getAttribute('aria-checked') !== 'true');

// A hotkey could not do what it was asked: say why, briefly, without taking the focus.
function showCue({code, hostId}) {
  const name = hostId ? hostName(hostId) : '', host = hostId ? hostOf(hostId) : null;
  const why = !host ? '' : !host.online ? 'It is not connected' : host.inputStatus === 'asleep' ? 'It is asleep'
    : host.inputStatus === 'unavailable' ? 'It is locked or can’t take input right now' : 'It can’t take the pointer right now';
  const messages = {
    'jump:unavailable':['Can’t go to ' + name,why],
    'jump:noComputer':['No computer has that number',''],
    'jump:noBack':['No computer to go back to yet',''],
    'jump:alone':['No other computer to go to',''],
    'jump:drag':['Release the mouse button first','Seam doesn’t switch computers in the middle of a drag'],
    'jump:noCapture':['This computer can’t share its keyboard right now',''],
    'stay:old':[name + ' needs a newer Seam for this','Update Seam there to keep the pointer on it'],
    'stay:notDriving':['Another computer is driving the pointer','Use its keyboard, or the menu on ' + name],
    'stay:unavailable':['Can’t reach ' + name,why],
    'clipboard:old':[name + ' needs a newer Seam for this','Update Seam there to open its clipboard history'],
    'clipboard:notDriving':['Another computer is driving the pointer','Use its keyboard to open the clipboard history on ' + name],
    'clipboard:unavailable':['Can’t reach ' + name,why],
  };
  const [title, detail] = messages[code] || [String(code),''];
  toast(title,detail,host ? host.os : null);
}
