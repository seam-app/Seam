// Settings → Input: the line under the modifier layout and the "See the shortcuts" list.
// The list comes from the same table the engine translates with (`get_shortcuts`).
const layoutLines = {
  positional: 'Keys keep their place: the key beside the space bar is ⌘ on a Mac and Alt on a PC. For the whole Space.',
  ctrlCmdSwap: 'Ctrl and ⌘ change places. Every other key is sent as it is. For the whole Space.',
  meaning: 'Shortcuts from another keyboard do here what they do at home: ⌘C from a Mac copies, Alt+Tab from a PC switches apps. Typing is not changed. This computer only.',
  none: 'Every key is sent as it is. For the whole Space.'
};
const shortcutGroups = [['editing','Editing and files'],['tabs','Tabs and browser'],['text','Moving in text'],
  ['system','System'],['kept','Kept as they are']];
// The layout the Input row shows: translation is this computer's own and sits on top of the Space's.
const shownLayout = options => options.shortcutTranslation ? 'meaning' : options.modifierLayout;
const layoutPatch = value => value === 'meaning' ? {shortcutTranslation:true} : {modifierLayout:value,shortcutTranslation:false};

let shortcutList;
function chordNode(chords) {
  const cell = node('span','sc-chords');
  if (!chords.length) cell.append(node('span','sc-none','—'));
  // The first spelling is the one Seam presses; the others are recognised too.
  chords.slice(0,2).forEach((caps,i) => {
    if (i) cell.append(node('span','sc-or','or'));
    const keys = node('span','keys');
    keys.append(...caps.map(cap => node('kbd','',cap)));
    cell.append(keys);
  });
  return cell;
}
function fillShortcuts(list) {
  const box = $('#sc-list');
  const out = [];
  for (const [group,title] of shortcutGroups) {
    const rows = list.shortcuts.filter(s => s.group === group);
    if (!rows.length) continue;
    const head = node('div','sc-row sc-head');
    head.append(node('span','',title),node('span','','Mac'),node('span','','Windows'));
    out.push(head);
    for (const s of rows) {
      const row = node('div','sc-row');
      const name = node('span','sc-name',s.name);
      if (s.withShift) name.append(node('small','','also with Shift'));
      if (s.note) name.title = s.note;
      row.append(name,chordNode(s.mac),chordNode(s.windows));
      out.push(row);
    }
  }
  const head = node('div','sc-row sc-head');
  head.append(node('span','','Not translated'));
  out.push(head);
  for (const n of list.notTranslated) {
    const row = node('div','sc-row sc-not');
    row.append(node('span','sc-name',n.what),node('span','sc-why',n.why));
    out.push(row);
  }
  box.replaceChildren(...out);
}
async function toggleShortcuts() {
  const more = $('#sc-more'), box = $('#sc-list');
  const open = more.getAttribute('aria-expanded') !== 'true';
  if (open && !shortcutList) {
    try { shortcutList = await invoke('get_shortcuts'); fillShortcuts(shortcutList); }
    catch (e) { toast(String(e)); return; }
  }
  more.setAttribute('aria-expanded',open);
  more.textContent = open ? 'Hide the shortcuts' : 'See the shortcuts';
  box.hidden = !open;
}
function renderShortcuts(options) {
  $('#sc-line').textContent = layoutLines[shownLayout(options)] || layoutLines.none;
}
$('#sc-more').onclick = toggleShortcuts;
