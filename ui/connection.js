/* host markers — index % 4: circle, square, triangle, diamond (8×8) */
const MKS = [
  '<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="3.25"/></svg>',
  '<svg viewBox="0 0 8 8"><rect x="1" y="1" width="6" height="6" rx="1"/></svg>',
  '<svg viewBox="0 0 8 8"><path d="M4 .8L7.4 7H.6z"/></svg>',
  '<svg viewBox="0 0 8 8"><path d="M4 .4L7.6 4 4 7.6.4 4z"/></svg>',
];

const linkSamples=new Map(), reportedMismatches=new Set(), reportedErrors=new Map(), dismissedHints=new Set();
let popHost=null, popTimer, popHover=false, tipEl=null;
const compatMismatch = compat => compat === 'older' || compat === 'newer';
// The link has been on its TCP fall-back for a while (`slowChannel` of a peer in the snapshot).
// Returns the words for it, or '' when there is no such state. An unusable time is left out,
// and so is one over 30 days ago: that is a wrong clock, not a slow link.
function slowChannelText(slow,now) {
  if (!slow || typeof slow!=='object' || Array.isArray(slow)) return '';
  const since=slow.sinceMs;
  if (!Number.isFinite(since) || since<=0 || since>now || now-since>30*86400000) return 'Slow channel';
  const minutes=Math.floor((now-since)/60000), hours=Math.floor(minutes/60), days=Math.floor(hours/24);
  return 'Slow channel for '+(minutes<1?'less than a minute':hours<1?minutes+' min'
    :days<1?hours+' h'+(minutes%60?' '+minutes%60+' min':''):days===1?'1 day':days+' days');
}
// Only a computer this one can talk to has a channel.
const slowChannelOf = h => h.id!==snapshot.local.id && h.online && !compatMismatch(h.compat) ? slowChannelText(h.slowChannel,Date.now()) : '';
// Which way is slow. This computer knows how it sends itself; the other direction is an estimate,
// hence "probably". Compared one by one: a lookup would also accept ['in'] or 'constructor'.
function slowDirectionText(h) {
  const way=slowChannelOf(h) && h.slowChannel.direction;
  if (way!=='out' && way!=='in' && way!=='both') return '';
  return 'From this computer: '+(way==='in'?'fast (UDP)':'slow (TCP)')+'. From '+h.name+': probably '+(way==='out'?'fast (UDP)':'slow (TCP)')+'.';
}
function marker(h) {
  const el=node('span','mk'+(h.online?'':' hollow'));
  el.setAttribute('aria-hidden','true'); el.innerHTML=MKS[h.index%4]; return el;
}
function resetConnections() {
  closePop(); linkSamples.clear(); reportedMismatches.clear(); reportedErrors.clear();
}
function rememberError(message) {
  const now=performance.now();
  for (const [key,at] of reportedErrors) if (now-at>2000) reportedErrors.delete(key);
  reportedErrors.set(message,now);
}
function isReportedError(message) { return performance.now()-(reportedErrors.get(message)??-Infinity)<2000; }
function protocolMismatch({hostId,local,remote,message}) {
  rememberError(message);
  if (!hostId || hostOf(hostId)) announceMismatch(hostId,remote>local?'newer':'older');
}
function announceMismatch(hostId,compat) {
  const key=hostId || 'unidentified-'+compat;
  if (reportedMismatches.has(key)) return;
  reportedMismatches.add(key);
  const h=hostOf(hostId);
  toast(h?h.name+' runs '+(compat==='older'?'an older':'a newer')+' Seam':'Update needed','Update Seam on all computers','update');
}
function sortHosts(a,b) {
  const local=snapshot.local.id;
  return (b.id===local)-(a.id===local) || b.online-a.online || a.name.localeCompare(b.name);
}
function trackLinks() {
  const second=Math.floor(performance.now()/1000);
  for (const id of linkSamples.keys()) if (!hostOf(id)?.online) linkSamples.delete(id);
  for (const h of hosts.values()) {
    if (!h.online || h.id===snapshot.local.id || !h.link) continue;
    const samples=(linkSamples.get(h.id)||[]).filter(p=>p.time>second-60);
    const q=h.link, rtt=q.rttMs ?? h.latencyMs;
    if (!Number.isFinite(rtt) && !Number.isFinite(q.jitterMs) && !(q.lossPct>0)) {
      h.grade=null; continue;
    }
    const rank=(v,fair,poor)=>v>=poor?2:v>=fair?1:0;
    const grade=Math.max(rank(rtt,15,50),rank(q.jitterMs,5,15),rank(q.lossPct,.5,2));
    const last=samples.at(-1);
    if (last?.time===second) { last.rtt=rtt; last.grade=Math.max(last.grade,grade); }
    else samples.push({time:second,rtt,grade});
    linkSamples.set(h.id,samples);
    h.grade=['Good','Fair','Poor'][Math.max(...samples.filter(p=>p.time>second-10).map(p=>p.grade))];
  }
}
function renderPeers() {
  const ul=$('#peers'), sorted=[...hosts.values()].sort(sortHosts);
  $('#peer-count').textContent=sorted.length;
  for (const [id,row] of peerRows) if (!hosts.has(id)) { row.remove(); peerRows.delete(id); }
  sorted.forEach((h,i)=>{
    let row=peerRows.get(h.id);
    if (!row) {
      row=node('li','peer'); row.dataset.host=h.id; row.tabIndex=0;
      row.onmouseenter=()=>{ setHover(h.id); clearTimeout(popTimer); popTimer=setTimeout(()=>openPop(h.id),400); };
      row.onmouseleave=()=>{ setHover(null); clearTimeout(popTimer); leavePop(); };
      row.onfocus=()=>{ clearTimeout(popTimer); openPop(h.id); };
      row.onblur=e=>{ if (!$('#qpop').contains(e.relatedTarget)) closePop(); };
      row.onkeydown=e=>{
        if (e.key==='Escape') { e.preventDefault(); closePop(); }
        // The tip in the popover has a button: Tab reaches it from the row.
        const button=popHost===h.id && tipEl?.isConnected && tipEl.querySelector('button');
        if (e.key==='Tab' && !e.shiftKey && button) { e.preventDefault(); button.focus(); }
      };
      peerRows.set(h.id,row);
    }
    const local=h.id===snapshot.local.id, update=compatMismatch(h.compat), ms=h.link?.rttMs??h.latencyMs;
    row.classList.toggle('active',h.online && h.id===snapshot.activeHost);
    row.classList.toggle('offline',!h.online); row.classList.toggle('hl',hovered===h.id);
    const meta=local?'Local':update?'Update':h.inputStatus==='asleep'?'Asleep':h.inputStatus==='unavailable'?'Input unavailable':!h.online?'Offline':ms==null?'':Math.round(ms)+' ms';
    row.replaceChildren(icon(h.os,'os'),node('span','nm',h.name),node('span',local||update?'badge':'meta',meta));
    // "Stay here": the pointer does not leave this computer at its screen edges.
    if (snapshot.stay?.host===h.id) {
      const pin=icon('lock','pin'); pin.title='The pointer stays on this computer';
      pin.setAttribute('role','img'); pin.setAttribute('aria-label','The pointer stays here'); row.append(pin);
    }
    if (!local && h.online && h.grade) {
      const bars=node('span','q'); bars.dataset.g=h.grade.toLowerCase();
      bars.setAttribute('role','img'); bars.setAttribute('aria-label','Connection '+h.grade);
      bars.append(node('i'),node('i'),node('i')); row.append(bars);
    }
    row.append(marker(h));
    const slow=slowChannelOf(h);
    row.classList.toggle('slow',!!slow);
    if (slow) row.append(node('small','',slow));
    if (ul.children[i]!==row) ul.insertBefore(row,ul.children[i]||null);
  });
  if (popHost) openPop(popHost);
}
function closePop() {
  clearTimeout(popTimer); peerRows.get(popHost)?.removeAttribute('aria-describedby');
  popHost=null; popHover=false; tipEl=null;
  const pop=$('#qpop'); pop.classList.remove('open','tip'); pop.replaceChildren();
}
// The pointer left the row or the popover. A popover with a tip can be entered (it has a
// button), so it waits a moment for the pointer to arrive; a plain one closes at once.
function leavePop() {
  const stay=()=>popHover || hovered===popHost || document.activeElement===peerRows.get(popHost) || $('#qpop').contains(document.activeElement);
  if (!tipEl) { if (!stay()) closePop(); return; }
  popTimer=setTimeout(()=>{ if (!stay()) closePop(); },250);
}
// An AWDL session of a Mac: one sentence about the cause and what helps, in this popover only.
function awdlTip(h) {
  const own=h.linkHint==='localAwdl', key=h.id+h.linkHint+h.name;
  if (tipEl?.dataset.key===key) return tipEl;
  const tip=node('div','tip'), list=node('ol'), hide=node('button','btn btn-secondary',"Don't show again");
  tip.dataset.key=key;
  tip.append(node('p','',(own?"This Mac's":h.name+"'s")+' Wi-Fi pauses several times a second whenever it talks to nearby Apple devices, and the pointer stutters.'));
  for (const step of ['Connect '+(own?'this Mac':'the Mac')+' with a network cable.','Set the router’s 5 GHz channel to 44\u00a0or\u00a0149.','Turn off Handoff on '+(own?'this Mac':'the Mac')+'.','Turn off AirPlay Receiver on '+(own?'this Mac':'the Mac')+'.'])
    list.append(node('li','',step));
  tip.append(node('h3','','What helps'),list,node('p','path','Handoff and AirPlay Receiver: System Settings, General, AirDrop & Handoff.'),hide);
  // Keep the keyboard focus where it is on a mouse click, so the popover stays open.
  hide.onpointerdown=e=>e.preventDefault();
  hide.onclick=()=>{ const row=peerRows.get(popHost); closePop(); row?.blur(); setOption('connectionTips',false); };
  hide.onblur=e=>{ if (e.relatedTarget!==peerRows.get(popHost)) closePop(); };
  hide.onkeydown=e=>{ if (e.key==='Escape') { e.preventDefault(); const row=peerRows.get(popHost); closePop(); row?.focus(); } };
  return tip;
}
function openPop(id) {
  const h=hostOf(id), row=peerRows.get(id), pop=$('#qpop');
  if (!row || !h || id===snapshot.local.id || (!h.online && !compatMismatch(h.compat))) return closePop();
  if (popHost!==id) closePop();
  popHost=id; row.setAttribute('aria-describedby','qpop');
  const title=node('div','qh'); title.innerHTML=ICON[h.os]; title.append(node('span','',h.name));
  // The tip keeps its element while it is shown, so a snapshot that arrives during a click
  // on its button, or while the button has the focus, does not take the button away.
  const awdl=!compatMismatch(h.compat) && (h.linkHint==='peerAwdl' || h.linkHint==='localAwdl') && snapshot.options.connectionTips!==false;
  tipEl=awdl?awdlTip(h):null;
  for (const child of [...pop.children]) if (child!==tipEl) child.remove();
  pop.prepend(title);
  pop.classList.toggle('tip',!!tipEl);
  if (compatMismatch(h.compat)) {
    title.after(node('p','','This computer runs '+(h.compat==='older'?'an older':'a newer')+' Seam. Update Seam on all computers.'));
  } else {
    const q=h.link||{}, samples=(linkSamples.get(id)||[]).filter(p=>Number.isFinite(p.rtt));
    title.append(node('em','',h.grade||'—'));
    const peak=Math.max(20,...samples.map(p=>p.rtt)), now=Math.floor(performance.now()/1000);
    const points=samples.map(p=>[(.5+(59-now+p.time)*207/59).toFixed(1),(27.5-p.rtt/peak*26).toFixed(1)].join(',')).join(' ');
    const chart=node('div'); chart.innerHTML='<svg class="spark" viewBox="0 0 208 28" aria-hidden="true"><path d="M0 27.5H208" stroke="var(--border)"/><polyline fill="none" stroke="currentColor" stroke-linejoin="round"/></svg>';
    chart.querySelector('polyline').setAttribute('points',points);
    const fmt=v=>Number.isFinite(v)?(v<10?v.toFixed(1):Math.round(v))+' ms':'—';
    const grid=node('dl');
    const rtt=q.rttMs??h.latencyMs;
    const slow=slowChannelOf(h), way=slowDirectionText(h);
    const fields={'Input (est. one-way)':fmt(Number.isFinite(rtt)?rtt/2:null),'Round trip':fmt(rtt),
      'RTT jitter':fmt(q.jitterMs),'UDP loss (in)':Number.isFinite(q.lossPct) && (q.transport==='udp' || q.lossPct>0)?q.lossPct.toFixed(2)+' %':'—',
      // This computer's own sending; the label says so when the text below names both ways.
      [way?'Transport (out)':'Transport']:({udp:'UDP','tcp-fallback':'TCP fallback',connecting:'Connecting'})[q.transport]||'—',Address:h.address||'—'};
    for (const [label,value] of Object.entries(fields)) grid.append(node('dt','',label),node('dd','',value));
    title.after(chart.firstChild,grid);
    // Repeated latency bursts: say calmly whose connection they come from.
    const hint=({peerUnstable:h.name+"'s connection is unsteady right now, usually its Wi-Fi. Other computers are fine.",
      localUnstable:"This computer's connection is unsteady right now, usually its Wi-Fi.",
      unstable:'This connection is unsteady right now.'})[h.linkHint];
    if (hint) grid.after(node('p','',hint));
    // Motion on the control connection: it works, but every lost packet is a visible pause.
    // Seam keeps trying the fast route and returns to it by itself.
    // Once that has lasted, `slowChannel` says since when, and a newer engine also which way.
    if (slow) grid.after(node('p','slow',slow),...(way?[node('p','',way)]:[]),
      node('p','','Fast packets between this computer and '+h.name+' are not getting through, so the cursor may lag.'),
      node('p','','Usually a firewall, a VPN or the network blocks UDP between the two computers. Seam returns to the fast path by itself once UDP gets through again.'));
    else if (q.transport==='tcp-fallback') grid.after(node('p','','Seam is on its slower route to '+h.name+': its fast packets (UDP) are not getting through. A firewall or a VPN on one of the two computers usually blocks them.'));
    if (tipEl && !tipEl.isConnected) pop.append(tipEl);
  }
  pop.classList.add('open');
  const r=row.getBoundingClientRect(), wr=win.getBoundingClientRect();
  pop.style.left=(r.right-wr.left+8)+'px';
  pop.style.top=Math.max(8,Math.min(r.top-wr.top-4,wr.height-pop.offsetHeight-8))+'px';
}
function renderBanners() {
  const el=$('#banners');
  // A saved Space whose network did not start: nothing can connect until Seam is restarted.
  const netError=snapshot.space && snapshot.networkError;
  if (netError) {
    if (el.dataset.host==='network-error' && el.dataset.prefix===netError) return;
    el.dataset.host='network-error'; el.dataset.prefix=netError;
    const banner=node('div','network-banner'), copy=node('div','btxt');
    banner.setAttribute('role','alert');
    copy.append(node('span','ttl','Seam could not start its network'),node('span','sub',netError+'. Restart Seam to try again.'));
    banner.append(icon('wifi'),copy); el.replaceChildren(banner);
    return;
  }
  // The engine's plain "awdl" hint only says that awdl0 exists, which is nearly always true on a Mac, and its advice
  // (AirDrop) did not match the measured cause. The connection popover now explains a detected session instead, so the
  // plain hint shows no banner. A host-qualified hint can still use this UI.
  const hints=snapshot.hints || [];
  const affected=Array.isArray(hints) ? [] : hints.awdl || [];
  const id=affected.find(host=>{
    const key='seam.hint.awdl.'+host;
    try { return !dismissedHints.has(key) && localStorage.getItem(key)!=='1'; }
    catch { return !dismissedHints.has(key); }
  });
  if (!id) { el.replaceChildren(); delete el.dataset.host; return; }
  const prefix=id===snapshot.local.id?'':(hostOf(id)?.name || '')+': ';
  if (el.dataset.host===id && el.dataset.prefix===prefix) return;
  el.dataset.host=id; el.dataset.prefix=prefix;
  const banner=node('div','network-banner'), copy=node('div','btxt'), dismiss=node('button','icon-btn');
  banner.setAttribute('role','status');
  copy.append(node('span','ttl',prefix+'AirDrop/Handoff can cause periodic lag on Wi-Fi'),node('span','sub','Turning off AirDrop improves smoothness'));
  dismiss.id='awdl-x'; dismiss.setAttribute('aria-label','Dismiss'); dismiss.innerHTML=ICON.close;
  dismiss.onclick=()=>{
    const key='seam.hint.awdl.'+id; dismissedHints.add(key);
    try { localStorage.setItem(key,'1'); } catch {}
    renderBanners();
  };
  dismiss.onkeydown=e=>{ if (e.key==='Escape') { e.preventDefault(); dismiss.click(); } };
  banner.append(icon('wifi'),copy,dismiss); el.replaceChildren(banner);
}
{
  const pop=$('#qpop');
  pop.onmouseenter=()=>{ popHover=true; clearTimeout(popTimer); };
  pop.onmouseleave=()=>{ popHover=false; leavePop(); };
}
