// Clipboard history: the tab with what this computer's clipboard held lately.
//
// What was copied is shown as text only, never as markup, and is asked for only while the tab
// is on screen. Leaving the tab or hiding the window takes it out of the page again.

let clipItems = [], clipLoadedAt = 0, clipRequest = 0, clipTimer, clipCurrent = null, clipWindowHidden = false;
const clipRows = new Map();
const clipList = $('#clip-list');
const clipOn = () => !!(snapshot?.space && snapshot.options.clipboardHistory);
const clipShown = () => win.dataset.tab === 'clipboard' && clipOn() && !document.hidden && !clipWindowHidden;
function setClipWindowHidden(hidden) {
  if (clipWindowHidden === hidden) return;
  clipWindowHidden = hidden;
  loadClips();
}

function clipAgo(ms) {
  const minutes = Math.floor(ms / 60000);
  return minutes < 1 ? 'just now' : minutes < 60 ? minutes + ' min ago' : Math.floor(minutes / 60) + ' h ago';
}
function clipSize(bytes) {
  return bytes < 1024 * 1024 ? Math.max(1,Math.round(bytes / 1024)) + ' KB' : (bytes / 1024 / 1024).toFixed(1) + ' MB';
}
function clipMeta(item) {
  const from = item.source.local ? 'This computer' : item.source.name || 'Another computer';
  return [from, clipAgo(item.ageMs + performance.now() - clipLoadedAt), item.restorable ? '' : clipSize(item.bytes) + ', too large to keep']
    .filter(Boolean).join(' · ');
}
function clipRow(item) {
  const row = node('li','clip');
  const main = node('button','clip-main'), picture = node('span','clip-pic'), body = node('span','clip-body');
  main.type = 'button';
  const text = node('span','clip-text'), meta = node('small');
  // Its own direction for each item: Hebrew or Arabic text must not turn the line around.
  text.dir = 'auto';
  body.append(text,meta);
  main.append(picture,body);
  main.onclick = () => putBack(item.id);
  main.onfocus = () => { clipCurrent = item.id; clipTabStops(); };
  const remove = node('button','icon-btn');
  remove.type = 'button'; remove.innerHTML = ICON.close; remove.title = 'Remove';
  remove.setAttribute('aria-label','Remove from the list');
  remove.onclick = () => removeClip(item.id);
  row.append(main,remove);
  return row;
}
function fillClipRow(row, item) {
  const [main, remove] = row.children, [picture, body] = main.children, [text, meta] = body.children;
  const image = item.kind === 'image';
  text.textContent = image ? 'Image' + (item.width ? ' ' + item.width + ' × ' + item.height : '') : item.preview || 'Blank text';
  text.classList.toggle('plain',!image && !!item.preview);
  meta.textContent = clipMeta(item);
  row.classList.toggle('gone',!item.restorable);
  const shown = picture.firstElementChild;
  if (item.thumbnail) {
    if (shown?.src !== item.thumbnail) {
      const img = node('img');
      img.alt = ''; img.draggable = false; img.src = item.thumbnail;
      picture.replaceChildren(img);
    }
  } else if (!shown) picture.innerHTML = image ? ICON.picture : ICON.text;
  remove.disabled = false;
}
/** One stop for the Tab key in the list, and the remove button of that same row. */
function clipTabStops() {
  for (const [id, row] of clipRows) for (const button of row.children) button.tabIndex = id === clipCurrent ? 0 : -1;
}
function renderClips() {
  const focused = clipList.contains(document.activeElement) ? document.activeElement : null;
  const removing = focused?.classList.contains('icon-btn');
  const before = [...clipRows.keys()].indexOf(clipCurrent);
  const keep = new Set(clipItems.map(item => item.id));
  for (const [id, row] of clipRows) if (!keep.has(id)) { row.remove(); clipRows.delete(id); }
  const rows = clipItems.map(item => {
    const row = clipRows.get(item.id) || clipRow(item);
    fillClipRow(row,item);
    return [item.id,row];
  });
  clipRows.clear();
  rows.forEach(([id,row],i) => {
    clipRows.set(id,row);
    if (clipList.children[i] !== row) clipList.insertBefore(row,clipList.children[i] || null);
  });
  // The row with the keyboard focus went away: go on with the one that took its place.
  if (!clipRows.has(clipCurrent)) clipCurrent = clipItems[Math.min(Math.max(before,0),clipItems.length - 1)]?.id ?? null;
  clipTabStops();
  if (focused && document.activeElement !== focused) {
    const row = clipRows.get(clipCurrent);
    if (row) row.children[removing ? 1 : 0].focus(); else $('#tab-clipboard').focus();
  }
  $('#clip-empty').hidden = !!clipItems.length;
  $('#clip-some').hidden = $('#clip-clear').hidden = !clipItems.length;
}
async function loadClips() {
  clearTimeout(clipTimer);
  const request = ++clipRequest;
  if (!clipShown()) {
    if (clipItems.length) { clipItems = []; renderClips(); }
    return;
  }
  try {
    const items = await invoke('clipboard_history');
    if (request !== clipRequest) return;
    clipItems = clipShown() ? items : []; clipLoadedAt = performance.now();
    renderClips();
  } catch (e) { toast(String(e)); }
  // The times in the list move on, and old items leave it.
  if (request === clipRequest && clipShown()) clipTimer = setTimeout(loadClips,30000);
}
async function putBack(id) {
  const item = clipItems.find(item => item.id === id);
  if (item && !item.restorable) { toast('Too large to keep','Copy it again where it came from'); return; }
  try {
    await invoke('restore_clipboard_item',{id});
    toast('On the clipboard','Paste it where you need it');
    clipCurrent = id;
  } catch (e) { toast(String(e)); }
  await loadClips();
  clipRows.get(id)?.scrollIntoView({block:'nearest'});
}
async function removeClip(id) {
  try { await invoke('remove_clipboard_item',{id}); } catch (e) { toast(String(e)); }
  await loadClips();
}
$('#clip-clear').onclick = async () => {
  try { await invoke('clear_clipboard_history'); } catch (e) { toast(String(e)); }
  await loadClips();
  $('#tab-clipboard').focus();
};
clipList.onkeydown = e => {
  if (e.ctrlKey || e.altKey || e.metaKey || e.shiftKey) return;
  const ids = clipItems.map(item => item.id), at = ids.indexOf(clipCurrent);
  const to = {ArrowDown:at + 1, ArrowUp:at - 1, Home:0, End:ids.length - 1}[e.key];
  if (to !== undefined) {
    e.preventDefault();
    clipRows.get(ids[Math.min(Math.max(to,0),ids.length - 1)])?.children[0].focus();
  } else if (e.key === 'Delete' || (e.key === 'Backspace' && win.dataset.chrome === 'mac')) {
    e.preventDefault();
    if (clipCurrent != null) removeClip(clipCurrent);
  }
};

/** After every snapshot: the tab exists only while the option is on. */
function renderClipboardTab() {
  const tab = $('#tab-clipboard'), on = clipOn();
  if (tab.hidden === !on) return;
  tab.hidden = !on;
  if (!on && win.dataset.tab === 'clipboard') setTab('settings');
  loadClips();
}
/** The hotkey: the window has just come to the front. */
async function openClipboard() {
  clipWindowHidden = false;
  await refresh();
  if (!snapshot?.space || win.dataset.modal) return;
  if (!clipOn()) {
    setTab('settings');
    $('#clip-group').scrollIntoView({block:'center'});
    toast('Clipboard history is off on this computer','Turn it on here to use it');
    $('#opt-history').focus();
    return;
  }
  setTab('clipboard');
  await loadClips();
  clipCurrent = clipItems[0]?.id ?? null;
  clipTabStops();
  $('#clipboard').scrollTop = 0;
  (clipRows.get(clipCurrent)?.children[0] || $('#tab-clipboard')).focus();
}
document.addEventListener('visibilitychange',loadClips);
