/* ---------- v0.8 in-app updater UI ---------- */
const UPD_ICON = {
  down: '<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M6 1.5v6.5M3.2 5.4L6 8.2l2.8-2.8M2 10.5h8"/></svg>',
  ring: '<svg class="ring" width="12" height="12" viewBox="0 0 12 12"><circle class="tr" cx="6" cy="6" r="4.5"/><circle class="pr" cx="6" cy="6" r="4.5"/></svg>',
  restart: '<svg width="12" height="12" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M11.5 7A4.5 4.5 0 113.2 4.6M2.8 2v2.8h2.8"/></svg>',
  info: '<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.2"><circle cx="6" cy="6" r="5.4"/><path d="M6 5.2v3.4M6 3.4v.4"/></svg>',
  close: '<svg width="10" height="10" viewBox="0 0 10 10" stroke="currentColor" stroke-width="1.2"><path d="M1 1l8 8M9 1L1 9"/></svg>'
};

let updateData = null;
let updatePopoverOpen = false;
let updatePopoverOpener = null;
let installBusy = false;
let installBusyState = null;
let checkBusy = false;
let channelBusy = false;
let manualUpToDate = false;
let lastPctText = null;
let lastPctTime = 0;
let lastRenderedState = null;
let lastPopoverKey = null;
let shownFailureKey = null;
let announcingFailure = false;

// An update that did not install. Contract: ARCHITECTURE.md, "A failed update".
// `u.blocked` (with state 'error'): Windows refused the installer, Seam never closed.
// `u.failed`: Seam closed for the update and came back in the old version.
let retryStep = false;       // Try again needs the usual install step
let retryNote = '';          // Try again found nothing to install: why
let hiddenBlockKey = null;   // the refusal whose pill was dismissed; Settings still says it

const POLICY_TEXT = 'The update can be installed only if that policy allows it. '
  + 'If an organization manages this computer, its administrator can help.';
// A protection of this computer refused the installer. The page has its own words for these codes.
// A download by hand meets the same refusal, so only another attempt is offered. The words never
// suggest switching a protection off, and only Smart App Control may change its mind by itself.
// A Map, so that a code like "constructor" finds nothing.
const REFUSALS = new Map([
  ['smartAppControl', to => "Smart App Control, a Windows protection, didn't let the installer run. "
    + 'Windows could not confirm that Seam ' + to + ' is safe. It may allow it later.'],
  ['appControl', () => "An app control policy on this computer didn't let the installer run. " + POLICY_TEXT],
  ['policy', () => "A policy on this computer doesn't allow the installer to run. " + POLICY_TEXT]
]);
const OTHER_COPY_TEXT = 'Another copy of Seam on this computer may have been updated instead of this one.';

const isBlocked = u => u?.state === 'error' && !!u.blocked;
const blockKey = u => isBlocked(u) ? u.available + '|' + u.blocked : null;
// Only an explicit true keeps a remembered refusal in Settings until Details is opened.
const isKnownBlock = u => isBlocked(u) && u.blockedKnown === true && !u.failed;

function blockedTitle(code) {
  if (code === 'antivirus') return 'Security software blocked the update';
  if (code === 'other') return "The update couldn't start";
  return 'Windows blocked the update';
}

function blockedRowText(u) {
  if (u.blocked === 'antivirus') return u.available + ' was blocked by security software';
  if (u.blocked === 'other') return u.available + ' was not installed';
  return u.available + ' was blocked by Windows';
}

const stillText = u => 'Seam is still on ' + u.current + ' and works as before.';

function blockedText(u) {
  const refusal = REFUSALS.get(u.blocked);
  return refusal ? refusal(u.available) + ' ' + stillText(u) : u.message || '';
}

function failedText(u) {
  const f = u.failed;
  const still = stillText(u);
  if (f.reason === 'notApplied') return 'Seam closed to update, but the new version did not start. ' + still;
  const refusal = REFUSALS.get(f.code);
  if (refusal) return refusal(f.to) + ' ' + still;
  if (f.code === 'antivirus') return 'Security software on this computer stopped the installer. ' + still;
  return "The installer couldn't start. " + still;
}

// One quiet toast per problem, and only when the window can be seen. The pill and Settings keep
// saying it afterwards.
async function announceUpdateProblem(u) {
  const keyOf = d => d?.failed ? 'failed|' + d.failed.to + '|' + d.failed.reason : isKnownBlock(d) ? null : blockKey(d);
  const key = keyOf(u);
  if (!key) { shownFailureKey = null; return; }
  if (key === shownFailureKey || announcingFailure) return;
  if (updatePopoverOpen) { shownFailureKey = key; return; }
  announcingFailure = true;
  try {
    // WebView2 can report a visible document while its native tray window is hidden.
    const visible = await window.__TAURI__.window.getCurrentWindow().isVisible();
    if (!visible || keyOf(updateData) !== key) return;
    shownFailureKey = key;
    // Short enough for one line in the smallest window.
    const text = u.failed ? u.failed.to + ' was not installed'
      : u.blocked === 'antivirus' ? 'The update was blocked' : blockedTitle(u.blocked);
    toast(text, 'See Settings');
  } catch (_) {
    // The pill and Settings say it anyway.
  } finally {
    announcingFailure = false;
  }
}

function displayUpdateState(u) {
  if (!u || !u.configured) return '';
  if (u.state === 'downloading') return 'downloading';
  if (u.state === 'ready') return 'ready';
  if (u.failed && !(retryStep && u.state === 'available')) return 'failed';
  if (u.state === 'available') return 'available';
  if (isKnownBlock(u)) return updatePopoverOpen ? 'error' : '';
  if (u.state === 'error' && u.available) return blockKey(u) && blockKey(u) === hiddenBlockKey ? '' : 'error';
  return '';
}

function interruptWarningText(interrupts) {
  if (!interrupts) return '';
  const parts = [];
  if (interrupts.cursor) parts.push('the shared cursor');
  if (interrupts.audio) parts.push('audio');
  if (interrupts.transfer) parts.push('a file transfer');
  if (!parts.length) return '';
  if (parts.length === 1) return 'Restarting interrupts ' + parts[0];
  if (parts.length === 2) return 'Restarting interrupts ' + parts[0] + ' and ' + parts[1];
  return 'Restarting interrupts ' + parts.slice(0, -1).join(', ') + ' and ' + parts[parts.length - 1];
}

function throttledPercent(u) {
  if (u.state !== 'downloading' || u.progress == null) {
    lastPctText = null;
    lastPctTime = 0;
    return null;
  }
  const pct = Math.max(0, Math.min(100, Math.round(u.progress * 100)));
  const text = pct + '%';
  const now = performance.now();
  if (lastPctText == null || pct === 100 || lastRenderedState !== 'downloading' || now - lastPctTime >= 500) {
    lastPctText = text;
    lastPctTime = now;
  }
  return lastPctText;
}

function isUpdatePopoverOpen() {
  return updatePopoverOpen;
}

function clearManualUpToDate() {
  if (!manualUpToDate) return;
  manualUpToDate = false;
  if (updateData) renderVersionRow(updateData);
}

function focusPopoverOnOpen(u) {
  const pop = $('#upop');
  const go = $('#upd-go');
  const warn = interruptWarningText(u?.interrupts);
  if (go && !go.disabled && go.classList.contains('btn-primary') && !warn) {
    go.focus();
  } else {
    pop.focus();
  }
}

function openUpdatePopover(opener) {
  if (hiddenBlockKey) {
    hiddenBlockKey = null;
    renderUpdate(updateData);
  }
  if (!updateData || !(displayUpdateState(updateData) || isKnownBlock(updateData))) return;
  if (win.dataset.modal) return;
  closePop();
  setPicker(false);
  updatePopoverOpen = true;
  updatePopoverOpener = opener || $('#upd');
  if (isKnownBlock(updateData)) renderUpdate(updateData);
  const pop = $('#upop');
  pop.classList.add('open');
  $('#upd').setAttribute('aria-expanded', 'true');
  renderUpdatePopover(updateData, true);
  focusPopoverOnOpen(updateData);
}

function focusTabIfLost() {
  if (document.activeElement === document.body || !document.activeElement?.offsetWidth) {
    $('.seg [role="tab"][aria-selected="true"]')?.focus();
  }
}

function closeUpdatePopover(restoreFocus = false) {
  if (!updatePopoverOpen) return;
  updatePopoverOpen = false;
  $('#upop').classList.remove('open');
  $('#upd').setAttribute('aria-expanded', 'false');
  const opener = updatePopoverOpener;
  updatePopoverOpener = null;
  if (isKnownBlock(updateData)) {
    // The title-bar button goes with the popover, so the focus cannot stay on it.
    if (document.activeElement === $('#upd')) restoreFocus = true;
    renderUpdate(updateData);
  }
  if (restoreFocus && opener && opener.isConnected && !opener.hidden && !opener.disabled) {
    opener.focus();
    focusTabIfLost();
  }
  retryNote = '';
  if (retryStep) {
    retryStep = false;
    renderUpdate(updateData);
  }
}

// The x of a failed or blocked update.
async function dismissUpdateProblem() {
  const wasFailed = !!updateData?.failed;
  hiddenBlockKey = wasFailed || isKnownBlock(updateData) ? null : blockKey(updateData);
  closeUpdatePopover(true);
  if (wasFailed) {
    try {
      await invoke('dismiss_update_failure');
      await refresh();
    } catch (e) { toast(String(e)); }
  } else {
    renderUpdate(updateData);
  }
  // The pill that had the focus may be gone now.
  focusTabIfLost();
}

// Both download errors and refusals keep the offer. Work may have started since the last try.
function retryInstallUpdate(expectedVersion) {
  if (updateData?.state !== 'error' || expectedVersion !== updateData.available) return;
  if (!interruptWarningText(updateData.interrupts)) return runInstallUpdate(expectedVersion);
  retryStep = true;
  renderUpdatePopover(updateData);
  focusPopoverOnOpen(updateData);
}

// Looks for the update again, then shows the usual install step with its warning.
async function retryFailedUpdate() {
  if (checkBusy) return;
  const failedVersion = updateData?.failed?.to;
  retryNote = '';
  if (updateData?.state !== 'available') {
    const check = runCheckUpdate();
    renderUpdatePopover(updateData);
    await check;
  }
  if (!updatePopoverOpen || !updateData?.failed) return;
  const hadFocus = $('#upop').contains(document.activeElement);
  if (updateData.state === 'available') retryStep = true;
  else if (updateData.state === 'error') retryNote = updateData.message || "Couldn't check for updates.";
  else if (updateData.state === 'idle') retryNote = 'No update was found.';
  renderUpdate(updateData);
  if (!hadFocus || !updatePopoverOpen) return;
  // Try again referred to the failed version. A different offer needs an explicit choice.
  if (updateData.available !== failedVersion) $('#upop').focus();
  else focusPopoverOnOpen(updateData);
}

function renderUpdatePill(u, disp, pctText) {
  const wrap = $('#updwrap');
  const btn = $('#upd');
  if (!wrap || !btn) return;

  const progressFraction = disp === 'downloading' && u.progress != null
    ? Math.max(0, Math.min(1, u.progress))
    : disp === 'ready' ? 1 : 0;
  wrap.style.setProperty('--p', String(progressFraction));

  if (!disp) {
    btn.classList.remove('indet');
    return;
  }

  let iconHtml = UPD_ICON.down;
  let label = 'Update';
  let ariaLabel = 'Update';
  let indet = false;

  if (disp === 'available') {
    iconHtml = UPD_ICON.down;
    label = 'Update';
    ariaLabel = 'Update available, Seam ' + (u.available || '');
  } else if (disp === 'downloading') {
    if (pctText != null) {
      iconHtml = UPD_ICON.ring;
      label = pctText;
      ariaLabel = 'Downloading update, ' + pctText;
    } else {
      iconHtml = '<span class="spinner"></span>';
      label = 'Updating';
      ariaLabel = 'Downloading update';
      indet = true;
    }
  } else if (disp === 'ready') {
    iconHtml = UPD_ICON.restart;
    label = 'Restart';
    ariaLabel = 'Update ready, restart Seam';
  } else if (disp === 'error') {
    iconHtml = UPD_ICON.info;
    label = 'Update';
    ariaLabel = isBlocked(u) ? blockedTitle(u.blocked) : 'Update failed';
  } else if (disp === 'failed') {
    iconHtml = UPD_ICON.info;
    label = 'Update';
    ariaLabel = 'Seam ' + u.failed.to + ' was not installed';
  }

  btn.classList.toggle('indet', indet);
  btn.setAttribute('aria-label', ariaLabel);

  const pillKey = disp + '|' + indet;
  if (btn.dataset.pillKey !== pillKey) {
    btn.dataset.pillKey = pillKey;
    btn.innerHTML = iconHtml + '<span class="ut"></span>';
  }
  const textEl = btn.querySelector('.ut');
  if (textEl && textEl.textContent !== label) {
    textEl.textContent = label;
  }
}

const MANUAL_UPDATE_TEXT = 'Seam was installed here from a .deb or .rpm package and does not update itself. '
  + 'Download the new package from github.com/seam-app/Seam/releases and install it over this one, '
  + 'or run the install script again.';

// The popover of a failed or blocked update: what happened, and only the ways out that can help.
function updateProblemContent(u) {
  const frag = document.createDocumentFragment();
  const f = u.failed;
  const code = f ? f.code : u.blocked;
  const head = node('div', 'head');
  const x = node('button', 'icon-btn');
  x.id = 'upd-x';
  x.type = 'button';
  x.setAttribute('aria-label', 'Dismiss');
  x.innerHTML = UPD_ICON.close;
  x.onclick = dismissUpdateProblem;
  head.append(node('h3', '', f ? 'Seam ' + f.to + ' was not installed' : blockedTitle(code)), x);
  frag.append(head, node('p', 'sub', f ? failedText(u) : blockedText(u)));
  // Only an installer that ran can have updated another copy.
  if (f?.reason === 'notApplied' && ['loose', 'programFiles'].includes(f.exe)) {
    frag.append(node('p', 'sub', OTHER_COPY_TEXT));
  }
  if (f && retryNote) frag.append(node('p', 'msg', retryNote));

  const acts = node('div', 'acts');
  // Security software or a policy would stop a download by hand as well.
  if (code !== 'antivirus' && !REFUSALS.has(code)) {
    const page = node('button', 'btn btn-secondary', 'Download page');
    page.id = 'upd-page';
    page.type = 'button';
    page.onclick = () => invoke('open_update_download_page').catch(e => toast(String(e)));
    acts.append(page);
  }
  const busy = f ? checkBusy || u.state === 'checking' : installBusy;
  const go = node('button', 'btn btn-secondary' + (busy ? ' busy' : ''), 'Try again');
  go.id = 'upd-go';
  go.type = 'button';
  go.disabled = busy;
  go.onclick = f ? retryFailedUpdate : () => retryInstallUpdate(u.available);
  acts.append(go);
  frag.append(acts);
  return frag;
}

function renderUpdatePopover(u, force = false) {
  const pop = $('#upop');
  if (!pop || !updatePopoverOpen) return;
  const disp = retryStep && u.state === 'error' && u.available && !u.failed ? 'available' : displayUpdateState(u);
  if (!disp) {
    closeUpdatePopover(false);
    return;
  }

  const pctText = throttledPercent(u);
  const warn = (disp === 'available' || disp === 'ready') ? interruptWarningText(u.interrupts) : '';
  const key = JSON.stringify([disp, u.available, u.notes, u.message, warn, pctText, installBusy, !!u.manual,
    u.blocked, u.failed, disp === 'failed' && [checkBusy, u.state, retryNote]]);
  if (!force && key === lastPopoverKey) return;
  lastPopoverKey = key;

  const focused = document.activeElement;
  const focusedId = focused && focused !== pop && pop.contains(focused) ? focused.id : '';
  const frag = document.createDocumentFragment();

  if (disp === 'failed' || (disp === 'error' && isBlocked(u))) {
    frag.append(updateProblemContent(u));
  } else if (disp === 'error') {
    frag.append(node('h3', '', "Couldn't update"));
    if (u.message) {
      frag.append(node('p', 'msg', u.message));
    }
    const acts = node('div', 'acts');
    const go = node('button', 'btn btn-secondary' + (installBusy ? ' busy' : ''), 'Retry');
    go.id = 'upd-go';
    go.type = 'button';
    go.disabled = installBusy;
    go.onclick = () => retryInstallUpdate(u.available);
    acts.append(go);
    frag.append(acts);
  } else {
    frag.append(node('h3', '', 'Seam ' + (u.available || '')));

    if (disp === 'available') {
      if (u.notes) {
        frag.append(node('p', 'notes', u.notes));
      }
      if (u.manual) {
        // Seam installed from a .deb or .rpm package does not update itself: it would have
        // to become the administrator for it. It says where the new package is.
        frag.append(node('p', 'sub', MANUAL_UPDATE_TEXT));
      } else {
        if (warn) {
          const w = node('p', 'warn');
          w.innerHTML = UPD_ICON.info;
          w.append(node('span', '', warn));
          frag.append(w);
        }
        const acts = node('div', 'acts');
        const cls = (warn ? 'btn btn-secondary' : 'btn btn-primary') + (installBusy ? ' busy' : '');
        const go = node('button', cls, warn ? 'Install anyway' : 'Install and restart');
        go.id = 'upd-go';
        go.type = 'button';
        go.disabled = installBusy;
        go.onclick = () => runInstallUpdate(u.available);
        acts.append(go);
        frag.append(acts);
      }
    } else if (disp === 'downloading') {
      const bar = node('div', 'bar');
      bar.append(node('i'));
      const prog = node('div', 'prog');
      prog.append(node('span', '', 'Downloading'), node('span', '', pctText || ''));
      frag.append(bar, prog);
    } else if (disp === 'ready') {
      frag.append(node('p', 'sub', 'Ready to install'));
      if (warn) {
        const w = node('p', 'warn');
        w.innerHTML = UPD_ICON.info;
        w.append(node('span', '', warn));
        frag.append(w);
      }
      const acts = node('div', 'acts');
      const cls = (warn ? 'btn btn-secondary' : 'btn btn-primary') + (installBusy ? ' busy' : '');
      const go = node('button', cls, warn ? 'Restart anyway' : 'Restart');
      go.id = 'upd-go';
      go.type = 'button';
      go.disabled = installBusy;
      go.onclick = () => runInstallUpdate(u.available);
      acts.append(go);
      frag.append(acts);
    }
  }

  pop.replaceChildren(frag);
  if (focusedId) {
    const next = document.getElementById(focusedId);
    if (next && !next.disabled) next.focus();
    else pop.focus();
  }
}

const channelOf = u => u?.channel === 'beta' ? 'beta' : 'stable';

// What the chosen channel means for this computer, under the Version list.
function channelNoteText(u) {
  if (!u || !u.configured) return '';
  if (channelOf(u) === 'beta') {
    return 'Beta gets test versions before they are released. Some things may work worse or break. All computers in a Space should run the same version.';
  }
  if (u.prerelease) {
    return 'This computer runs a beta version. It stays on it until a newer stable version is released: Seam does not go back to an older version.';
  }
  return 'Stable gets released versions only. Beta also gets test versions before they are released.';
}

function renderChannel(u) {
  const group = $('#channel');
  const row = $('#channel-row');
  const note = $('#channel-note');
  if (!group || !row || !note) return;
  row.hidden = !u || !u.configured;
  note.textContent = channelNoteText(u);
  const channel = channelOf(u);
  // An update that is downloading or waiting for its restart was chosen on the current channel.
  const locked = channelBusy || u?.state === 'downloading' || u?.state === 'ready';
  group.setAttribute('aria-disabled', locked);
  for (const b of group.children) {
    const on = b.dataset.v === channel;
    b.setAttribute('aria-checked', on);
    b.tabIndex = on ? 0 : -1;
    b.disabled = locked;
  }
}

// Saves the channel, then looks for updates on it. Throws when the app refuses the change.
async function applyChannel(channel) {
  if (channelBusy) return;
  channelBusy = true;
  renderChannel(updateData);
  try {
    await invoke('set_update_channel', {channel});
    await refresh();
  } finally {
    channelBusy = false;
    renderChannel(updateData);
  }
  runCheckUpdate();
}

function chooseChannel(channel, opener) {
  if (channelBusy || !updateData?.configured || channel === channelOf(updateData)) return;
  // Beta is saved only after the question is answered (see the dialog's OK handler in app.js).
  if (channel === 'beta') { openModal('beta', opener); return; }
  // Back to Stable needs no question: nothing is installed or removed. The note under the list
  // says what happens to a beta that is already installed.
  applyChannel('stable').catch(e => toast(String(e)));
}

function renderVersionRow(u) {
  const ver = $('#ver');
  const sub = $('#ver-sub');
  const btn = $('#ver-go');
  if (!ver || !sub || !btn) return;

  ver.textContent = u?.current || '';
  $('#ver-beta').hidden = !u?.prerelease;
  renderChannel(u);
  if (!u || !u.configured) {
    sub.textContent = '';
    sub.removeAttribute('title');
    btn.hidden = true;
    return;
  }

  if (u.failed && u.state !== 'downloading' && u.state !== 'ready') {
    sub.textContent = u.failed.to + ' was not installed';
    sub.removeAttribute('title');
    btn.hidden = false;
    btn.disabled = false;
    btn.classList.remove('busy');
    btn.textContent = 'Details';
    return;
  }

  const effectiveChecking = checkBusy || u.state === 'checking';
  btn.classList.toggle('busy', effectiveChecking);
  btn.disabled = effectiveChecking;

  if (effectiveChecking) {
    btn.hidden = false;
    btn.textContent = 'Check for updates';
    return;
  }

  sub.removeAttribute('title');
  if (u.state === 'idle') {
    sub.textContent = manualUpToDate ? 'Up to date' : '';
    btn.hidden = false;
    btn.textContent = 'Check for updates';
  } else if (u.state === 'available') {
    sub.textContent = (u.available || '') + ' available';
    btn.hidden = false;
    btn.textContent = 'Update';
  } else if (u.state === 'downloading') {
    const pct = throttledPercent(u);
    sub.textContent = pct
      ? 'Downloading ' + (u.available || '') + ' · ' + pct
      : 'Downloading ' + (u.available || '');
    btn.hidden = true;
  } else if (u.state === 'ready') {
    sub.textContent = (u.available || '') + ' ready';
    btn.hidden = false;
    btn.textContent = 'Restart';
  } else if (u.state === 'error' && !u.available) {
    sub.textContent = "Couldn't check";
    if (u.message) sub.title = u.message;
    btn.hidden = false;
    btn.textContent = 'Check for updates';
  } else if (isBlocked(u)) {
    sub.textContent = blockedRowText(u);
    btn.hidden = false;
    btn.textContent = 'Details';
  } else if (u.state === 'error' && u.available) {
    sub.textContent = "Couldn't update";
    btn.hidden = false;
    btn.textContent = 'Retry';
  }
}

function renderUpdate(u) {
  const offerChanged = u?.available !== updateData?.available;
  if (offerChanged || u?.state !== updateData?.state || u?.blocked !== updateData?.blocked) retryStep = false;
  // The replacement action reuses the same id. Enter must not accept a different version.
  if (offerChanged && updatePopoverOpen && document.activeElement === $('#upd-go')) $('#upop').focus();
  updateData = u || null;
  if (installBusy && u && u.state !== installBusyState) {
    installBusy = false;
    installBusyState = null;
  }
  const disp = displayUpdateState(u);
  win.dataset.upd = disp;
  announceUpdateProblem(u);

  const pctText = u ? throttledPercent(u) : null;
  if (u) {
    renderUpdatePill(u, disp, pctText);
    renderVersionRow(u);
  } else {
    renderVersionRow(null);
  }

  if (!disp) {
    closeUpdatePopover(false);
  } else if (updatePopoverOpen && u) {
    renderUpdatePopover(u);
  }
  lastRenderedState = u?.state || null;
}

async function runCheckUpdate() {
  if (checkBusy || !updateData?.configured) return;
  checkBusy = true;
  manualUpToDate = false;
  renderVersionRow(updateData);
  const started = performance.now();
  try {
    const res = await invoke('check_update');
    const wait = Math.max(0, 600 - (performance.now() - started));
    if (wait > 0) await new Promise(r => setTimeout(r, wait));
    if (res && res.state === 'idle') {
      manualUpToDate = true;
    }
  } catch (_) {
    const wait = Math.max(0, 600 - (performance.now() - started));
    if (wait > 0) await new Promise(r => setTimeout(r, wait));
    // Error arrives via snapshot (state === 'error', available === null) and renders in Settings row.
  } finally {
    checkBusy = false;
    await refresh().catch(() => {});
    if (updateData) renderVersionRow(updateData);
  }
}

async function runInstallUpdate(expectedVersion) {
  if (installBusy || !expectedVersion || expectedVersion !== updateData?.available) return;
  installBusy = true;
  installBusyState = updateData.state;
  renderUpdatePopover(updateData, true);
  try {
    await invoke('install_update', {expectedVersion});
  } catch (_) {
    // A newer offer may have won the race. Refresh it without starting it.
    if (updateData?.state === 'error') retryStep = false;
    installBusy = false;
    installBusyState = null;
    await refresh().catch(() => {});
  }
}

function wireUpdate() {
  const pill = $('#upd');
  const pop = $('#upop');
  const wrap = $('#updwrap');
  const verGo = $('#ver-go');

  for (const b of $('#channel')?.children || []) b.onclick = () => chooseChannel(b.dataset.v, b);

  if (pill) {
    pill.onclick = () => {
      if (updatePopoverOpen) closeUpdatePopover(false);
      else openUpdatePopover(pill);
    };
  }

  if (verGo) {
    verGo.onclick = () => {
      if (!updateData) return;
      const disp = displayUpdateState(updateData);
      if (disp === 'available' || disp === 'ready' || disp === 'error'
        || disp === 'failed' || isBlocked(updateData)) {
        openUpdatePopover(verGo);
      } else {
        runCheckUpdate();
      }
    };
  }

  document.addEventListener('pointerdown', e => {
    if (!updatePopoverOpen) return;
    if (wrap && wrap.contains(e.target)) return;
    if (verGo && verGo.contains(e.target)) return;
    closeUpdatePopover(false);
  }, true);

  if (pop) {
    pop.addEventListener('focusout', e => {
      if (!updatePopoverOpen) return;
      const next = e.relatedTarget;
      if (next && wrap && wrap.contains(next)) return;
      // Allow focus to move into rebuilt child elements inside pop without closing.
      requestAnimationFrame(() => {
        if (updatePopoverOpen && wrap && !wrap.contains(document.activeElement)) {
          closeUpdatePopover(false);
        }
      });
    });
  }

  window.addEventListener('blur', () => {
    if (updatePopoverOpen) closeUpdatePopover(false);
  });
}
