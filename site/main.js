/* Seam website: tabs, copy buttons, latest-release links, scroll reveals.
   Everything here is progressive enhancement: without JS the page still works. */
(function () {
  'use strict';

  var root = document.documentElement;
  var REPO = 'seam-app/Seam';
  var SITE = 'https://seam-beta.vercel.app';
  var RELEASES = 'https://github.com/' + REPO + '/releases/latest';
  // Every release, betas too: the latest stable release may have no Linux packages.
  var LINUX_RELEASES = 'https://github.com/' + REPO + '/releases';
  var API = 'https://api.github.com/repos/' + REPO + '/releases/latest';

  var ICON_COPY = '<svg class="i-copy" width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.2" aria-hidden="true"><rect x="4.5" y="4.5" width="7.5" height="7.5" rx="1.5"/><path d="M9.5 2.5V2a.5.5 0 00-.5-.5H2.5a1 1 0 00-1 1V9a.5.5 0 00.5.5h.5"/></svg>';
  var ICON_CHECK = '<svg class="i-check" width="14" height="14" viewBox="0 0 14 14" fill="none" stroke="currentColor" stroke-width="1.4" aria-hidden="true"><path d="M2.5 7.4l3 3 6-6.4"/></svg>';

  var $$ = function (sel, ctx) { return Array.prototype.slice.call((ctx || document).querySelectorAll(sel)); };
  var currentOs = function () { var os = root.getAttribute('data-os'); return os === 'mac' || os === 'linux' ? os : 'win'; };

  /* ---------- OS tabs ---------- */
  function selectOs(os, focus) {
    root.setAttribute('data-os', os);
    $$('[role="tab"][data-os]').forEach(function (tab) {
      var on = tab.getAttribute('data-os') === os;
      tab.setAttribute('aria-selected', on ? 'true' : 'false');
      tab.tabIndex = on ? 0 : -1;
      if (on && focus) tab.focus();
    });
    updateAutoDownload();
  }

  $$('[role="tablist"]').forEach(function (list) {
    var tabs = $$('[role="tab"]', list);
    tabs.forEach(function (tab, i) {
      tab.addEventListener('click', function () { selectOs(tab.getAttribute('data-os')); });
      tab.addEventListener('keydown', function (e) {
        var next = null;
        if (e.key === 'ArrowRight') next = tabs[(i + 1) % tabs.length];
        else if (e.key === 'ArrowLeft') next = tabs[(i - 1 + tabs.length) % tabs.length];
        else if (e.key === 'Home') next = tabs[0];
        else if (e.key === 'End') next = tabs[tabs.length - 1];
        if (next) { e.preventDefault(); selectOs(next.getAttribute('data-os'), true); }
      });
    });
  });

  /* ---------- copy buttons ---------- */
  var live = document.createElement('div');
  live.setAttribute('aria-live', 'polite');
  live.style.cssText = 'position:absolute;width:1px;height:1px;overflow:hidden;clip:rect(0 0 0 0);white-space:nowrap';
  document.body.appendChild(live);

  function fallbackCopy(text) {
    var ta = document.createElement('textarea');
    ta.value = text;
    ta.setAttribute('readonly', '');
    ta.style.cssText = 'position:fixed;top:0;left:0;opacity:0';
    document.body.appendChild(ta);
    ta.select();
    ta.setSelectionRange(0, text.length); // for iPhones, where select() alone may select nothing
    var ok = false;
    try { ok = document.execCommand('copy'); } catch (err) { ok = false; }
    document.body.removeChild(ta);
    return ok;
  }

  function copyText(text) {
    if (navigator.clipboard && window.isSecureContext) {
      return navigator.clipboard.writeText(text).then(function () { return true; }, function () { return fallbackCopy(text); });
    }
    return Promise.resolve(fallbackCopy(text));
  }

  $$('[data-copy]').forEach(function (btn) {
    btn.innerHTML = ICON_COPY + ICON_CHECK;
    btn.title = 'Copy';
    var timer = 0;
    btn.addEventListener('click', function () {
      var code = btn.parentNode.querySelector('code');
      if (!code) return;
      copyText(code.textContent.trim()).then(function (ok) {
        if (!ok) { live.textContent = 'Copy failed. Select the command and copy it.'; return; }
        btn.classList.add('done');
        live.textContent = 'Copied to clipboard';
        clearTimeout(timer);
        timer = setTimeout(function () { btn.classList.remove('done'); live.textContent = ''; }, 1600);
      });
    });
  });

  /* ---------- phones and tablets: send the page to a computer ---------- */
  $$('[data-send]').forEach(function (btn) {
    var status = btn.parentNode.querySelector('.send-status');

    function copyLink() {
      copyText(SITE).then(function (ok) {
        if (document.activeElement !== btn) btn.focus({ preventScroll: true }); // the copy fallback takes the focus
        status.textContent = ok ? 'Link copied. Paste it in a message to yourself.' : 'Copy failed. The address is ' + SITE.replace('https://', '');
      });
    }

    btn.addEventListener('click', function () {
      status.textContent = '';
      if (!navigator.share) { copyLink(); return; }
      navigator.share({ title: 'Seam', url: SITE }).catch(function (err) {
        // AbortError: the person closed the share sheet. InvalidStateError: it is still open.
        if (err && (err.name === 'AbortError' || err.name === 'InvalidStateError')) return;
        copyLink();
      });
    });
  });

  /* ---------- latest release: download links and version ---------- */
  var assets = { win: null, mac: null, linux: null };
  var DL_LABELS = { win: 'Download for Windows', mac: 'Download for macOS', linux: 'Download for Linux' };

  function updateAutoDownload() {
    var os = currentOs();
    $$('[data-dl="auto"]').forEach(function (a) {
      a.href = assets[os] || (os === 'linux' ? LINUX_RELEASES : RELEASES);
      var label = a.querySelector('[data-dl-label]');
      if (label) label.textContent = DL_LABELS[os];
    });
  }

  function applyRelease(rel) {
    if (!rel || typeof rel !== 'object') return;
    var list = Array.isArray(rel.assets) ? rel.assets : [];
    list.forEach(function (a) {
      var name = String(a && a.name || '');
      var url = String(a && a.browser_download_url || '');
      if (url.indexOf('https://github.com/') !== 0) return;
      if (/_x64-setup\.exe$/i.test(name)) assets.win = url;
      else if (/\.dmg$/i.test(name)) assets.mac = url;
      else if (/\.AppImage$/i.test(name)) assets.linux = url;
    });
    if (assets.win) $$('[data-dl="win"]').forEach(function (a) { a.href = assets.win; });
    if (assets.mac) $$('[data-dl="mac"]').forEach(function (a) { a.href = assets.mac; });
    if (assets.linux) $$('[data-dl="linux"]').forEach(function (a) { a.href = assets.linux; });
    updateAutoDownload();

    var tag = String(rel.tag_name || '').trim();
    if (/^v?\d+\.\d+\.\d+[\w.-]*$/.test(tag)) {
      var bare = tag.replace(/^v/, '');
      $$('[data-version]').forEach(function (el) { el.textContent = 'v' + bare; });
      $$('[data-version-text]').forEach(function (el) { el.textContent = bare; });
    }
  }

  function loadRelease() {
    var KEY = 'seam-latest-release';
    try {
      var cached = JSON.parse(sessionStorage.getItem(KEY) || 'null');
      if (cached && Date.now() - cached.t < 10 * 60 * 1000) { applyRelease(cached.r); return; }
    } catch (err) { /* storage may be unavailable */ }

    if (!window.fetch) return;
    fetch(API, { headers: { Accept: 'application/vnd.github+json' } })
      .then(function (res) { return res.ok ? res.json() : null; })
      .then(function (rel) {
        if (!rel) return;
        var slim = {
          tag_name: rel.tag_name,
          assets: (rel.assets || []).map(function (a) { return { name: a.name, browser_download_url: a.browser_download_url }; })
        };
        applyRelease(slim);
        try { sessionStorage.setItem(KEY, JSON.stringify({ t: Date.now(), r: slim })); } catch (err) { /* ignore */ }
      })
      .catch(function () { /* keep the links to the releases page */ });
  }

  selectOs(currentOs());
  loadRelease();

  /* ---------- top bar border on scroll ---------- */
  var bar = document.querySelector('.topbar');
  var ticking = false;
  function onScroll() {
    if (ticking) return;
    ticking = true;
    requestAnimationFrame(function () {
      if (bar) bar.classList.toggle('scrolled', window.scrollY > 8);
      ticking = false;
    });
  }
  window.addEventListener('scroll', onScroll, { passive: true });
  onScroll();

  /* ---------- scroll reveals ---------- */
  var items = $$('.reveal');
  var reduce = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
  if (reduce || !('IntersectionObserver' in window)) {
    items.forEach(function (el) { el.classList.add('in'); });
    return;
  }
  // Stagger siblings that share a parent (card grids, step lists).
  items.forEach(function (el) {
    var sibs = $$(':scope > .reveal', el.parentNode);
    var i = sibs.indexOf(el);
    if (sibs.length > 1 && i > 0) el.style.setProperty('--d', Math.min(i, 5) * 0.06 + 's');
  });
  var io = new IntersectionObserver(function (entries) {
    entries.forEach(function (entry) {
      if (entry.isIntersecting) {
        entry.target.classList.add('in');
        io.unobserve(entry.target);
      }
    });
  }, { rootMargin: '0px 0px -8% 0px', threshold: 0.08 });
  items.forEach(function (el) { io.observe(el); });
})();
