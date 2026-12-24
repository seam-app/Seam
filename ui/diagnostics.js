/* ---------- Settings → Diagnostics: save the numeric logs as one file ---------- */
// The app answers with a path inside Downloads ("Seam-logs/<name>") or with one of these codes.
const DIAG_ERRORS = new Map([
  ['busy', 'Seam is already saving the logs. Wait a moment.'],
  ['too-soon', 'Wait 10 seconds and press again.'],
  ['nothing', 'There are no logs to save yet. Use Seam for a while and press again.'],
  ['no-folder', "Seam couldn't find the Downloads folder on this computer."],
  ['no-access', "Seam isn't allowed to save to Downloads. Allow it in the system's privacy settings and press again."],
  ['disk-full', 'There is not enough free space on the disk. Free some space and press again.'],
  ['too-many', 'There are already 20 saved files. Delete old ones from Downloads / Seam-logs and press again.'],
  ['failed', "The logs couldn't be saved. Press again."]
]);
const DIAG_FOLDER_ERROR = "The folder couldn't be opened. Look for Seam-logs in Downloads.";

let diagState = 'idle';     // idle, saving, saved, or a code from DIAG_ERRORS
let diagSaved = '';         // the last saved file, as shown
let diagSlow = false;       // saving takes long: the system may be asking for access
let diagFolderFailed = false;

function renderDiagnostics() {
  const saving = diagState === 'saving';
  const save = $('#diag-save');
  save.disabled = $('#diag-quick').disabled = saving;
  save.classList.toggle('busy', saving);
  save.textContent = saving ? 'Saving' : 'Save logs';

  const error = DIAG_ERRORS.get(diagState);
  const file = saving ? '' : diagSaved;
  const notes = [];
  if (file) notes.push(node('small', 'path', file));
  if (file && error) notes.push(node('small', '', error));
  if (saving && diagSlow) notes.push(node('small', '', 'If your computer asks for access to Downloads, allow it.'));
  if (diagFolderFailed) notes.push(node('small', '', DIAG_FOLDER_ERROR));
  const title = saving ? 'Saving the logs' : file ? 'Saved' : error || '';

  $('#diag-status').dataset.k = diagState;
  $('#diag-text').replaceChildren(title, ...notes);
  // The button itself is never rebuilt, so it keeps the focus.
  $('#diag-show').hidden = !file && diagState !== 'too-many';
}

async function saveDiagnostics() {
  if (diagState === 'saving') return;
  const opener = document.activeElement;
  diagState = 'saving';
  diagSlow = diagFolderFailed = false;
  renderDiagnostics();
  const slowTimer = setTimeout(() => { diagSlow = true; renderDiagnostics(); }, 2000);
  const started = performance.now();
  let result;
  try {
    const {path} = await invoke('save_diagnostics');
    diagSaved = 'Downloads / ' + path.replace('/', ' / ');
    result = 'saved';
  } catch (e) {
    result = DIAG_ERRORS.has(e) ? e : 'failed';
    // These two say nothing new about the file that was saved before them.
    if (result !== 'busy' && result !== 'too-soon') diagSaved = '';
  }
  // Long enough to see that the press did something.
  const wait = 600 - (performance.now() - started);
  if (wait > 0) await new Promise(r => setTimeout(r, wait));
  clearTimeout(slowTimer);
  diagState = result;
  renderDiagnostics();
  // A disabled button drops the focus. The sidebar button hands it to the group instead.
  const focused = document.activeElement, group = $('#diag-group');
  if (focused === group) $('#diag-save').focus({preventScroll:true});
  else if (!focused || focused === document.body) opener?.focus({preventScroll:true});
}

async function showDiagnosticsFolder() {
  diagFolderFailed = false;
  try { await invoke('show_diagnostics_folder'); }
  catch (_) { diagFolderFailed = true; }
  // A new save may have started meanwhile; it has its own status.
  if (diagState === 'saving') diagFolderFailed = false;
  renderDiagnostics();
}

function wireDiagnostics() {
  $('#diag-save').onclick = saveDiagnostics;
  $('#diag-show').onclick = showDiagnosticsFolder;
  $('#diag-quick').onclick = () => {
    // The save starts first: every second after a glitch counts.
    saveDiagnostics();
    setTab('settings');
    const group = $('#diag-group');
    group.scrollIntoView({block:'center'});
    group.focus({preventScroll:true});
  };
}
