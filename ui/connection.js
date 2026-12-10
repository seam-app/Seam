/* host markers — index % 4: circle, square, triangle, diamond (8×8) */
const MKS = [
  '<svg viewBox="0 0 8 8"><circle cx="4" cy="4" r="3.25"/></svg>',
  '<svg viewBox="0 0 8 8"><rect x="1" y="1" width="6" height="6" rx="1"/></svg>',
  '<svg viewBox="0 0 8 8"><path d="M4 .8L7.4 7H.6z"/></svg>',
  '<svg viewBox="0 0 8 8"><path d="M4 .4L7.6 4 4 7.6.4 4z"/></svg>',
];

const linkSamples=new Map(), reportedMismatches=new Set(), reportedErrors=new Map(), dismissedHints=new Set();
let popHost=null, popTimer;
const compatMismatch = compat => compat === 'older' || compat === 'newer';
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
      row.onmouseleave=()=>{ setHover(null); clearTimeout(popTimer); if (document.activeElement!==row) closePop(); };
      row.onfocus=()=>{ clearTimeout(popTimer); openPop(h.id); };
      row.onblur=closePop;
      row.onkeydown=e=>{ if (e.key==='Escape') { e.preventDefault(); closePop(); } };
      peerRows.set(h.id,row);
    }
    const local=h.id===snapshot.local.id, update=compatMismatch(h.compat), ms=h.link?.rttMs??h.latencyMs;
    row.classList.toggle('active',h.online && h.id===snapshot.activeHost);
    row.classList.toggle('offline',!h.online); row.classList.toggle('hl',hovered===h.id);
    const meta=local?'Local':update?'Update':h.inputStatus==='asleep'?'Asleep':h.inputStatus==='unavailable'?'Input unavailable':!h.online?'Offline':ms==null?'':Math.round(ms)+' ms';
    row.replaceChildren(icon(h.os,'os'),node('span','nm',h.name),node('span',local||update?'badge':'meta',meta));
    if (!local && h.online && h.grade) {
      const bars=node('span','q'); bars.dataset.g=h.grade.toLowerCase();
      bars.setAttribute('role','img'); bars.setAttribute('aria-label','Connection '+h.grade);
      bars.append(node('i'),node('i'),node('i')); row.append(bars);
    }
    row.append(marker(h));
    if (ul.children[i]!==row) ul.insertBefore(row,ul.children[i]||null);
  });
  if (popHost) openPop(popHost);
}
function closePop() {
  clearTimeout(popTimer); peerRows.get(popHost)?.removeAttribute('aria-describedby');
  popHost=null; $('#qpop').classList.remove('open');
}
function openPop(id) {
  const h=hostOf(id), row=peerRows.get(id), pop=$('#qpop');
  if (!row || !h || id===snapshot.local.id || (!h.online && !compatMismatch(h.compat))) return closePop();
  if (popHost!==id) closePop();
  popHost=id; row.setAttribute('aria-describedby','qpop');
  const title=node('div','qh'); title.innerHTML=ICON[h.os]; title.append(node('span','',h.name));
  pop.replaceChildren(title);
  if (compatMismatch(h.compat)) {
    pop.append(node('p','','This computer runs '+(h.compat==='older'?'an older':'a newer')+' Seam. Update Seam on all computers.'));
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
    const fields={'Input (est. one-way)':fmt(Number.isFinite(rtt)?rtt/2:null),'Round trip':fmt(rtt),
      'RTT jitter':fmt(q.jitterMs),'UDP loss (in)':Number.isFinite(q.lossPct) && (q.transport==='udp' || q.lossPct>0)?q.lossPct.toFixed(2)+' %':'—',
      Transport:({udp:'UDP','tcp-fallback':'TCP fallback',connecting:'Connecting'})[q.transport]||'—',Address:h.address||'—'};
    for (const [label,value] of Object.entries(fields)) grid.append(node('dt','',label),node('dd','',value));
    pop.append(chart.firstChild,grid);
    // Repeated latency bursts: say calmly whose connection they come from.
    const hint=({peerUnstable:h.name+"'s connection is unsteady right now, usually its Wi-Fi. Other computers are fine.",
      localUnstable:"This computer's connection is unsteady right now, usually its Wi-Fi.",
      unstable:'This connection is unsteady right now.'})[h.linkHint];
    if (hint) pop.append(node('p','',hint));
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
  // The current engine reports local AWDL. A host-qualified hint can use the same UI.
  const hints=snapshot.hints || [];
  const affected=Array.isArray(hints) ? (hints.includes('awdl')?[snapshot.local.id]:[]) : hints.awdl || [];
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
