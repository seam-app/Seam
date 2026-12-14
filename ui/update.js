/* ---------- v0.8 in-app updater UI ---------- */
const UPD_ICON = {
  down: '<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M6 1.5v6.5M3.2 5.4L6 8.2l2.8-2.8M2 10.5h8"/></svg>',
  ring: '<svg class="ring" width="12" height="12" viewBox="0 0 12 12"><circle class="tr" cx="6" cy="6" r="4.5"/><circle class="pr" cx="6" cy="6" r="4.5"/></svg>',
  restart: '<svg width="12" height="12" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"><path d="M11.5 7A4.5 4.5 0 113.2 4.6M2.8 2v2.8h2.8"/></svg>',
  info: '<svg width="12" height="12" viewBox="0 0 12 12" fill="none" stroke="currentColor" stroke-width="1.2"><circle cx="6" cy="6" r="5.4"/><path d="M6 5.2v3.4M6 3.4v.4"/></svg>'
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

function displayUpdateState(u) {
  if (!u || !u.configured) return '';
  if (u.state === 'available') return 'available';
  if (u.state === 'downloading') return 'downloading';
  if (u.state === 'ready') return 'ready';
  if (u.state === 'error' && u.available) return 'error';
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
  if (!updateData || !displayUpdateState(updateData)) return;
  if (win.dataset.modal) return;
  closePop();
  setPicker(false);
  updatePopoverOpen = true;
  updatePopoverOpener = opener || $('#upd');
  const pop = $('#upop');
  pop.classList.add('open');
  $('#upd').setAttribute('aria-expanded', 'true');
  renderUpdatePopover(updateData, true);
  focusPopoverOnOpen(updateData);
}

function closeUpdatePopover(restoreFocus = false) {
  if (!updatePopoverOpen) return;
  updatePopoverOpen = false;
  $('#upop').classList.remove('open');
  $('#upd').setAttribute('aria-expanded', 'false');
  const opener = updatePopoverOpener;
  updatePopoverOpener = null;
  if (restoreFocus && opener && opener.isConnected && !opener.hidden && !opener.disabled) {
    opener.focus();
  }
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
    ariaLabel = 'Update failed';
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

function renderUpdatePopover(u, force = false) {
  const pop = $('#upop');
  if (!pop || !updatePopoverOpen) return;
  const disp = displayUpdateState(u);
  if (!disp) {
    closeUpdatePopover(false);
    return;
  }

  const pctText = throttledPercent(u);
  const warn = (disp === 'available' || disp === 'ready') ? interruptWarningText(u.interrupts) : '';
  const key = JSON.stringify([disp, u.available, u.notes, u.message, warn, pctText, installBusy, !!u.manual]);
  if (!force && key === lastPopoverKey) return;
  lastPopoverKey = key;

  const hadFocusOnGo = document.activeElement && document.activeElement.id === 'upd-go';
  const frag = document.createDocumentFragment();

  if (disp === 'error') {
    frag.append(node('h3', '', "Couldn't update"));
    if (u.message) {
      frag.append(node('p', 'msg', u.message));
    }
    const acts = node('div', 'acts');
    const go = node('button', 'btn btn-secondary' + (installBusy ? ' busy' : ''), 'Retry');
    go.id = 'upd-go';
    go.type = 'button';
    go.disabled = installBusy;
    go.onclick = runInstallUpdate;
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
        go.onclick = runInstallUpdate;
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
      go.onclick = runInstallUpdate;
      acts.append(go);
      frag.append(acts);
    }
  }

  pop.replaceChildren(frag);
  if (hadFocusOnGo) {
    const nextGo = $('#upd-go');
    if (nextGo && !nextGo.disabled) nextGo.focus();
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
  } else if (u.state === 'error' && u.available) {
    sub.textContent = "Couldn't update";
    btn.hidden = false;
    btn.textContent = 'Retry';
  }
}

function renderUpdate(u) {
  updateData = u || null;
  if (installBusy && u && u.state !== installBusyState) {
    installBusy = false;
    installBusyState = null;
  }
  const disp = displayUpdateState(u);
  win.dataset.upd = disp;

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

async function runInstallUpdate() {
  if (installBusy || !updateData) return;
  installBusy = true;
  installBusyState = updateData.state;
  renderUpdatePopover(updateData, true);
  try {
    await invoke('install_update');
  } catch (_) {
    // Rejection transitions state to 'error' via snapshot; no toast.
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
      if (disp === 'available' || disp === 'ready' || disp === 'error') {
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
