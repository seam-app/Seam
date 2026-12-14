/* Canvas coordinates stay in OS logical units until the last rendering step. */
const tiles = new Map();
const layoutErrors = new Map();
let selected, hovered, keyMove, hintTimer, submittedLayout, submittedVersion;
let guides = [], ignoredErrorVersion = -1;
const SNAP_PX = 8, MIN_TOUCH = 100;
/* center snap (screen px): engages in a smaller window than edges, then holds until the release distance */
const CENTER_SNAP_PX = 4, CENTER_RELEASE_PX = 12;
const displayKey = d => d.host + '/' + d.displayId;
const position = d => ({gx:d.gx, gy:d.gy});
function changedHost(h) {
  return h.locked !== h.savedLock || h.displays.some(d => d.gx !== d.savedX || d.gy !== d.savedY);
}
function isDirty() {
  return layoutErrors.size > 0 || [...hosts.values()].some(changedHost);
}
function updateButtons() {
  const dirty = isDirty(), button = $('#apply');
  const automatic = snapshot?.arrangementNotice === 'automatic';
  button.disabled = (!dirty && !automatic) || applying;
  button.classList.toggle('busy', applying);
  button.setAttribute('aria-busy', applying);
  $('#revert').disabled = !dirty || applying;
  $('.layout-update').hidden = !dirty || !conflicted;
  const note = $('#arrangement-note');
  const message = automatic ? 'New setup — arranged automatically, press Apply to save'
    : snapshot?.arrangementNotice === 'restored' ? 'Restored saved arrangement for this setup' : '';
  if (note.textContent !== message) note.textContent = message;
  note.hidden = !message;
}
function resetArrange() {
  selected = hovered = keyMove = submittedLayout = null;
  layoutErrors.clear(); ignoredErrorVersion = -1;
  guides = []; hideHint();
}
function bbox(ds) {
  const x = Math.min(...ds.map(d => d.gx)), y = Math.min(...ds.map(d => d.gy));
  return {x, y, w:Math.max(...ds.map(d => d.gx+d.w))-x, h:Math.max(...ds.map(d => d.gy+d.h))-y};
}
function refit() {
  const W = canvas.clientWidth, H = canvas.clientHeight, ds = allDisplays();
  if (drag || !W || !H || !ds.length) return;
  const bottom = 64 + (selected ? 24 : 0);
  const b = bbox(ds), width = Math.max(32,W-96), height = Math.max(32,H-88-bottom);
  const hint = win.dataset.empty === '1' ? $('.empty-hint') : null;
  const room = hint?.offsetHeight ? Math.max(32,hint.offsetTop-88-12) : height;
  const scale = Math.min(width/b.w, height/b.h, room/b.h, .11);
  fit = {x:b.x, y:b.y, scale, ox:48+(width-b.w*scale)/2,
    oy:88+Math.min((height-b.h*scale)/2, room-b.h*scale)};
}
const sx = gx => fit.ox + (gx-fit.x)*fit.scale;
const sy = gy => fit.oy + (gy-fit.y)*fit.scale;
function rect(el,x,y,w,h) {
  el.style.left=x+'px'; el.style.top=y+'px'; el.style.width=w+'px'; el.style.height=h+'px';
}
function selectHost(id) {
  if (drag || selected === id) return;
  selected = id; win.dataset.sel=id?'1':'';
  refit(); renderCanvas();
}
function setHover(id) {
  hovered = id;
  for (const [host,row] of peerRows) row.classList.toggle('hl',host === id);
  for (const el of canvas.querySelectorAll('[data-host]')) {
    el.classList.toggle('hl',el.dataset.host === id);
  }
}
function makeTile(hostId,id) {
  const el = node('div','display');
  el.dataset.host = hostId; el.dataset.id = id;
  el.tabIndex = 0; el.setAttribute('role','button');
  const current = () => hostOf(hostId)?.displays.find(d => d.id === id);
  el.onpointerdown = e => startDrag(e,hostOf(hostId),current());
  el.onkeydown = e => tileKey(e,hostOf(hostId),current());
  el.onblur = () => finishKeyMove();
  el.onmouseenter = () => setHover(hostId);
  el.onmouseleave = () => setHover(null);
  return el;
}
function renderCanvas() {
  if (!snapshot) return;
  const stale = new Set(tiles.keys());
  canvas.querySelectorAll('.host-chip,.hostbox,.joint,.guide').forEach(el => el.remove());
  let index = 0;
  for (const h of hosts.values()) {
    if (!h.displays.length) continue;
    const active = h.online && h.id === snapshot.activeHost;
    const movingHost = drag?.moving && drag.host === h.id;
    const detached = movingHost && !h.locked && !connected(h.displays);
    const locked = h.locked;
    for (const d of h.displays) {
      const key = displayKey(d);
      let el = tiles.get(key);
      if (!el) { el = makeTile(h.id,d.id); tiles.set(key,el); }
      if (canvas.children[index] !== el) canvas.insertBefore(el,canvas.children[index] || null);
      index++; stale.delete(key);
      const moving = movingHost && drag.moving.includes(d);
      el.className = 'display';
      for (const [cls,on] of Object.entries({primary:d.primary, active, offline:!h.online, hl:hovered===h.id,
        sel:selected===h.id, dragging:moving, 'needs-touch':detached && !moving})) el.classList.toggle(cls,!!on);
      el.title = h.name+' · '+d.name+', '+d.w+' by '+d.h+(locked?', arrangement locked':'');
      el.setAttribute('aria-label',el.title);
      el.setAttribute('aria-pressed',selected===h.id);
      el.style.setProperty('--tint','var(--tint-'+h.index%4+')');
      const w=d.w*fit.scale, ht=d.h*fit.scale;
      rect(el,sx(d.gx),sy(d.gy),w,ht);
      el.replaceChildren();
      const tagged = hosts.size > 1 || locked;
      if (ht >= (tagged ? 52 : 40)) {
        if (w >= 110) el.append(node('span','dn',d.name));
        if (w >= 88) {
          const res=node('span','dr',d.w+' × '+d.h);
          if (d.scale > 1) res.append(node('em','',' @'+d.scale+'x'));
          el.append(res);
        }
      }
      if (tagged && w >= 28 && ht >= 24) {
        const tag = node('span','tmk'); tag.append(marker(h));
        if (locked) tag.append(icon('lock10')); el.append(tag);
      }
      if (w >= 40 && layoutErrors.has(h.id)) el.append(icon('i10','terr'));
      if (active && d.primary) el.append(icon('cursor','cursor'));
    }
    if (locked) {
      const b=bbox(h.displays), box=node('div','hostbox');
      box.dataset.host=h.id; box.classList.toggle('show',selected===h.id);
      box.classList.toggle('hl',hovered===h.id); box.classList.toggle('drag',!!movingHost);
      rect(box,sx(b.x)-6,sy(b.y)-6,b.w*fit.scale+12,b.h*fit.scale+12); canvas.append(box);
    } else if (selected===h.id || movingHost) drawJoints(h, movingHost);
    drawChip(h, active);
  }
  for (const key of stale) { tiles.get(key).remove(); tiles.delete(key); }
  for (const g of guides) {
    const el = node('div','guide '+(g.v == null ? 'h':'v')+(g.c ? ' c':''));
    if (g.v == null) el.style.top = Math.round(sy(g.h))+'px';
    else el.style.left = Math.round(sx(g.v))+'px';
    canvas.append(el);
  }
  renderSelection();
}
function drawJoints(h, moving) {
  for (let i=0; i<h.displays.length; i++) {
    for (const other of h.displays.slice(i+1)) {
      const edge = sharedEdge(h.displays[i],other);
      if (!edge) continue;
      const el = node('div','joint'+(moving?' on':''));
      if (edge.x != null) rect(el,sx(edge.x)-1,sy(edge.y1)+3,2,Math.max(0,(edge.y2-edge.y1)*fit.scale-6));
      else rect(el,sx(edge.x1)+3,sy(edge.y)-1,Math.max(0,(edge.x2-edge.x1)*fit.scale-6),2);
      canvas.append(el);
    }
  }
}
function drawChip(h,active) {
  const chip=node('div','host-chip');
  chip.dataset.host=h.id;
  for (const [cls,on] of Object.entries({active,offline:!h.online,sel:selected===h.id,hl:hovered===h.id})) chip.classList.toggle(cls,on);
  if (hosts.size>1) chip.append(marker(h));
  chip.append(icon(h.os),node('span','chip-name',h.name));
  if (h.id===snapshot.local.id) chip.append(node('span','badge','Local'));
  if (h.locked) chip.append(icon('lock10','ind'));
  if (snapshot.audio?.outputHost===h.id) {
    const flowing=['streaming','receiving'].includes(snapshot.audio.state);
    const speaker=icon(flowing?'spkOn12':'spk',flowing?'ind':'ind dim'); speaker.title='Audio output'; chip.append(speaker);
  }
  if (h.inputStatus==='asleep') chip.append(node('span','','· Asleep'));
  else if (!h.online) chip.append(node('span','',compatMismatch(h.compat)?'· Update needed':'· Offline'));
  if (layoutErrors.has(h.id)) chip.append(node('span','','· Not applied'));
  canvas.append(chip);
  const p=h.displays.find(d=>d.primary) || h.displays[0], s=fit.scale;
  const band={gx:p.gx, gy:p.gy-30/s, w:Math.max(p.w,200/s), h:30/s};
  const flip=sy(p.gy)-26<8 || allDisplays().some(d=>d!==p && hit(band,d));
  chip.style.top=(flip?sy(p.gy+p.h)+10:sy(p.gy)-26)+'px';
  chip.style.left=Math.max(8,Math.min(sx(p.gx)-1,canvas.clientWidth-chip.offsetWidth-8))+'px';
}
function renderSelection() {
  const bar=$('#selbar'), h=hostOf(selected);
  win.dataset.sel=h?'1':'';
  bar.classList.toggle('show',!!h);
  if (!h) { bar.replaceChildren(); delete bar.dataset.signature; return; }
  const error=layoutErrors.get(h.id)?.message;
  const signature=JSON.stringify([h.id,h.name,h.os,h.online,h.index,h.displays.length,hosts.size,error]);
  if (signature!==bar.dataset.signature) {
    bar.dataset.signature=signature;
    const who=node('div','who');
    if (hosts.size>1) who.append(marker(h));
    const count=h.displays.length;
    who.append(icon(h.os),node('span','',h.name),node('small','',count+(count===1?' display':' displays')));
    bar.replaceChildren(who);
    if (count>1) {
      const label=node('label','lockrow'), toggle=node('button','switch');
      toggle.id='lock-sw'; toggle.setAttribute('role','switch');
      label.append(icon('lock'),node('span','',"Don’t change this computer’s display arrangement"),toggle);
      toggle.onclick=()=>toggleLock(hostOf(selected)); bar.append(node('span','vsep'),label);
    }
    if (error) {
      const line=node('div','serr'); line.setAttribute('role','alert');
      line.append(icon('info12'),node('span','','Couldn’t arrange displays · '+error)); bar.append(line);
    }
  }
  const toggle=$('#lock-sw');
  if (toggle) {
    toggle.setAttribute('aria-checked',h.locked);
    toggle.closest('label').classList.toggle('on',h.locked); toggle.disabled=applying;
  }
  win.style.setProperty('--selbar-height',bar.offsetHeight+'px');
}
/* ---------- geometry ---------- */
function sharedEdge(a,b){
  if (a.gx+a.w===b.gx || b.gx+b.w===a.gx){ const x = a.gx+a.w===b.gx ? b.gx : a.gx;
    const y1=Math.max(a.gy,b.gy), y2=Math.min(a.gy+a.h,b.gy+b.h); if (y2>y1) return {x,y1,y2}; }
  if (a.gy+a.h===b.gy || b.gy+b.h===a.gy){ const y = a.gy+a.h===b.gy ? b.gy : a.gy;
    const x1=Math.max(a.gx,b.gx), x2=Math.min(a.gx+a.w,b.gx+b.w); if (x2>x1) return {y,x1,x2}; }
  return null;
}
function connected(ds){
  if (ds.length<2) return true;
  const seen = new Set([0]), q=[0];
  while(q.length){ const i=q.pop(); ds.forEach((d,j)=>{ if(!seen.has(j) && sharedEdge(ds[i],d)){ seen.add(j); q.push(j); } }); }
  return seen.size===ds.length;
}
const hit = (a,b)=> a.gx<b.gx+b.w && a.gx+a.w>b.gx && a.gy<b.gy+b.h && a.gy+a.h>b.gy;
function overlapsAny(moving){ const others = allDisplays().filter(o=>!moving.includes(o)); return moving.some(a=>others.some(b=>hit(a,b))); }

/* snap: moving edges vs every other display's edges (incl. same computer); threshold max(12 units, 8px).
   Centers snap to centers within CENTER_SNAP_PX and hold until CENTER_RELEASE_PX (`hold` = per-drag state).
   Per axis the closest candidate wins, ties → center. A center snap that would break the touch rule
   or overlap is dropped for the edge/free placement when that one is valid. */
function snap(moving, orig, dx, dy, hold={}){
  const thr = Math.max(12, SNAP_PX/fit.scale), others = allDisplays().filter(o=>!moving.includes(o));
  const engage = CENTER_SNAP_PX/fit.scale, release = CENTER_RELEASE_PX/fit.scale;
  let bx=null, by=null, gx=null, gy=null; const center={};
  const offer=(ax,k,e,i)=>{ const win=hold[ax]?.i===i && hold[ax]?.e===e ? release : engage;
    if (Math.abs(k)<win && (!center[ax] || Math.abs(k)<Math.abs(center[ax].k))) center[ax]={k,e,i,c:true}; };
  orig.forEach((m,i)=>{
    const d=moving[i], ml=m.gx+dx, mr=ml+d.w, mt=m.gy+dy, mb=mt+d.h;
    others.forEach(o=>{
      [[ml,o.gx],[ml,o.gx+o.w],[mr,o.gx],[mr,o.gx+o.w]].forEach(([a,e])=>{ const k=e-a; if(Math.abs(k)<thr&&(bx===null||Math.abs(k)<Math.abs(bx))){bx=k;gx=e;} });
      [[mt,o.gy],[mt,o.gy+o.h],[mb,o.gy],[mb,o.gy+o.h]].forEach(([a,e])=>{ const k=e-a; if(Math.abs(k)<thr&&(by===null||Math.abs(k)<Math.abs(by))){by=k;gy=e;} });
      const cx=o.gx+o.w/2, cy=o.gy+o.h/2;
      offer('x',Math.round(cx-(ml+d.w/2)),cx,i); offer('y',Math.round(cy-(mt+d.h/2)),cy,i);
    });
  });
  const ex = bx===null ? null : {k:bx,e:gx}, ey = by===null ? null : {k:by,e:gy};
  const pick=(edge,c)=> c && (!edge || Math.abs(c.k)<=Math.abs(edge.k)) ? c : edge;
  let px=pick(ex,center.x), py=pick(ey,center.y);
  const h=hostOf(moving[0]?.host);
  if ((px?.c || py?.c) && h && !h.locked && h.displays.length>1) {
    const before=moving.map(position);
    const valid=([x,y])=>{
      orig.forEach((m,i)=>{ moving[i].gx=m.gx+dx+(x?.k||0); moving[i].gy=m.gy+dy+(y?.k||0); });
      return connected(h.displays) && !overlapsAny(moving);
    };
    const xs=px?.c ? [px,ex,null] : [px], ys=py?.c ? [py,ey,null] : [py];
    const ok=xs.flatMap(x=>ys.map(y=>[x,y])).find(valid);
    moving.forEach((d,i)=>Object.assign(d,before[i]));
    if (ok) [px,py]=ok;
  }
  hold.x = px?.c ? {i:px.i,e:px.e} : null; hold.y = py?.c ? {i:py.i,e:py.e} : null;
  const guides=[]; if(px) guides.push({v:px.e,c:!!px.c}); if(py) guides.push({h:py.e,c:!!py.c});
  return { dx:dx+(px?.k||0), dy:dy+(py?.k||0), guides };
}

/* touch rule: a computer's own displays must form one edge-connected group (macOS / Windows requirement).
   If a committed move breaks it, move the display to the nearest position that touches a sibling
   (shared edge ≥ min(100 units, shorter side)), never overlapping anything. None found → spring back. */
function ensureTouch(h, d, orig){
  if (h.locked || h.displays.length<2 || connected(h.displays)) return true;
  const x0=d.gx, y0=d.gy; let best=null;
  const clamp=(v,a,b)=>Math.max(a,Math.min(b,v));
  h.displays.filter(s=>s!==d).forEach(s=>{
    const tv = Math.min(MIN_TOUCH, d.h, s.h), th = Math.min(MIN_TOUCH, d.w, s.w);
    const ys = clamp(y0, s.gy-d.h+tv, s.gy+s.h-tv), xs = clamp(x0, s.gx-d.w+th, s.gx+s.w-th);
    [[s.gx+s.w, ys],[s.gx-d.w, ys],[xs, s.gy+s.h],[xs, s.gy-d.h]].forEach(([x,y])=>{
      d.gx=x; d.gy=y;
      if (!overlapsAny([d]) && connected(h.displays)){ const dist=Math.hypot(x-x0,y-y0); if(!best||dist<best.dist) best={x,y,dist}; }
    });
  });
  if (best){ d.gx=best.x; d.gy=best.y; showHint(h.os); return true; }
  if (orig){ d.gx=orig.gx; d.gy=orig.gy; } else { d.gx=x0; d.gy=y0; }
  return false;
}

function showHint(os) {
  const hint=$('#chint');
  hint.replaceChildren(icon('info'),node('span','',({mac:'macOS',linux:'Linux'}[os]||'Windows')+' requires this computer’s displays to touch — snapped'));
  hint.classList.add('show'); clearTimeout(hintTimer); hintTimer=setTimeout(hideHint,4000);
}
function hideHint() { clearTimeout(hintTimer); $('#chint').classList.remove('show'); }
function startDrag(e,h,d) {
  if (!d || e.button!==0 || drag || applying) return;
  finishKeyMove();
  const el=e.currentTarget, moving=h.locked?h.displays:[d], orig=moving.map(position);
  const startX=e.clientX, startY=e.clientY, hold={};
  drag={host:h.id,cancel:()=>finish(true)};
  el.setPointerCapture(e.pointerId);
  function move(ev) {
    if (ev.pointerId!==e.pointerId) return;
    const dx=ev.clientX-startX, dy=ev.clientY-startY;
    if (!drag.moving && Math.hypot(dx,dy)<3) return;
    if (!drag.moving) { drag.moving=moving; hideHint(); }
    const result=snap(moving,orig,Math.round(dx/fit.scale),Math.round(dy/fit.scale),hold);
    moving.forEach((m,i)=>{ m.gx=orig[i].gx+result.dx; m.gy=orig[i].gy+result.dy; });
    guides=result.guides; renderCanvas(); updateButtons();
  }
  function up(ev) { if (ev.pointerId===e.pointerId) finish(ev.type!=='pointerup'); }
  function finish(cancel) {
    el.removeEventListener('pointermove',move);
    for (const type of ['pointerup','pointercancel','lostpointercapture']) el.removeEventListener(type,up);
    if (el.hasPointerCapture(e.pointerId)) el.releasePointerCapture(e.pointerId);
    const moved=!!drag.moving; drag=null; guides=[];
    if (cancel || overlapsAny(moving)) moving.forEach((m,i)=>Object.assign(m,orig[i]));
    else if (moved) ensureTouch(h,d,orig[0]);
    else selectHost(h.id);
    if (queuedSnapshot) { const latest=queuedSnapshot; queuedSnapshot=null; receive(latest); }
    renderCanvas(); updateButtons();
  }
  el.addEventListener('pointermove',move);
  for (const type of ['pointerup','pointercancel','lostpointercapture']) el.addEventListener(type,up);
}
function finishKeyMove() {
  if (!keyMove) return;
  const {host,id,orig}=keyMove; keyMove=null;
  const h=hostOf(host), d=h?.displays.find(d=>d.id===id);
  if (d) { ensureTouch(h,d,orig); renderCanvas(); updateButtons(); }
}
function tileKey(e,h,d) {
  if (!d || applying || drag) return;
  const step=e.shiftKey?100:10;
  const delta={ArrowLeft:[-step,0], ArrowRight:[step,0], ArrowUp:[0,-step], ArrowDown:[0,step]}[e.key];
  if (delta) {
    e.preventDefault();
    keyMove ??= {host:h.id,id:d.id,orig:position(d)};
    const moving=h.locked?h.displays:[d];
    for (const m of moving) { m.gx+=delta[0]; m.gy+=delta[1]; }
    if (overlapsAny(moving)) for (const m of moving) { m.gx-=delta[0]; m.gy-=delta[1]; }
    renderCanvas(); updateButtons();
  } else if (e.key==='Enter' || e.key===' ') {
    e.preventDefault(); selectHost(h.id);
  } else if (e.key.toLowerCase()==='l' && h.displays.length>1 && !e.ctrlKey && !e.metaKey) {
    e.preventDefault(); toggleLock(h);
  }
}
function toggleLock(h) {
  if (applying || drag || !h || h.displays.length<2) return;
  finishKeyMove(); h.locked=!h.locked;
  if (h.locked) {
    const p=h.displays.find(d=>d.primary) || h.displays[0], start=position(p);
    const before=h.displays.map(position);
    const known=h.displays.every(d=>Number.isFinite(d.localX) && Number.isFinite(d.localY));
    if (known) for (const d of h.displays) {
      d.gx=start.gx+d.localX-p.localX; d.gy=start.gy+d.localY-p.localY;
    }
    if (!known || overlapsAny(h.displays)) for (const d of h.displays) { d.gx=d.savedX; d.gy=d.savedY; }
    if (overlapsAny(h.displays)) h.displays.forEach((d,i)=>Object.assign(d,before[i]));
  }
  renderCanvas(); updateButtons();
}

function draftLayout() {
  const hostLocks={...snapshot.layout.hostLocks};
  for (const h of hosts.values()) hostLocks[h.id]=h.locked;
  const placements=allDisplays().map(({host,displayId,gx,gy,w,h})=>({host,displayId,gx,gy,w,h}));
  return {...snapshot.layout, placements, hostLocks};
}
function matchesInventory(h, layout) {
  if (!h?.displays.length) return false;
  const tiles=layout.placements.filter(p=>p.host===h.id);
  const primary=h.displays.find(d=>d.primary) || h.displays[0];
  const anchor=tiles.find(p=>p.displayId===primary.id);
  return !!anchor && tiles.length===h.displays.length && tiles.every(p=>{
    const d=h.displays.find(d=>d.id===p.displayId);
    return d && p.gx-anchor.gx===d.localX-primary.localX && p.gy-anchor.gy===d.localY-primary.localY;
  });
}
async function apply() {
  if (applying || drag) return;
  finishKeyMove();
  if (!isDirty() && snapshot?.arrangementNotice !== 'automatic') return;
  const code=snapshot.space?.code;
  applying=true; updateButtons(); renderSelection();
  const layout=draftLayout(), previousErrors=new Map(layoutErrors);
  const pending=[...hosts.values()].filter(h=>h.online && h.id!==snapshot.local.id && !h.locked &&
    (changedHost(h) || layoutErrors.has(h.id)) && !matchesInventory(h,layout)).map(h=>h.id);
  submittedLayout=layout; submittedVersion=null;
  try {
    const version=await invoke('apply_layout',{layout,returnVersion:true});
    if (code!==snapshot.space?.code || submittedLayout!==layout) return;
    submittedVersion=version;
    for (const [host,error] of previousErrors) if (layoutErrors.get(host)===error) layoutErrors.delete(host);
    // An OS rejection can arrive before the command reply identifies this commit.
    for (const [id,error] of layoutErrors) if (error.version===version) restoreAttempt(id,layout);
    await refresh();
    if (code!==snapshot.space?.code || submittedLayout!==layout) return;
    // A local commit can finish before a remote computer applies its OS arrangement.
    // Its next display inventory confirms the actual origins. Offline edits remain staged for reconnect.
    const deadline=performance.now()+10000;
    while (pending.some(id=>!layoutErrors.has(id) && !matchesInventory(hostOf(id),layout))) {
      if (performance.now()>=deadline) {
        for (const id of pending) if (!layoutErrors.has(id) && !matchesInventory(hostOf(id),layout)) {
          layoutError({hostId:id,layoutVersion:version,message:'Timed out'});
        }
        break;
      }
      await new Promise(resolve=>setTimeout(resolve,100));
      if (code!==snapshot.space?.code || submittedLayout!==layout) return;
    }
    for (const h of hosts.values()) {
      if (layoutErrors.has(h.id)) continue;
      h.locked=h.savedLock;
      for (const d of h.displays) { d.gx=d.savedX; d.gy=d.savedY; }
    }
    conflicted=false; refit();
  } catch (e) {
    if (!isReportedError(String(e))) toast(String(e));
  } finally { applying=false; renderCanvas(); updateButtons(); }
}
function restoreAttempt(id,layout) {
  const h=hostOf(id);
  if (!h || changedHost(h)) return;
  h.locked=layout.hostLocks[id] ?? true;
  for (const d of h.displays) {
    const attempted=layout.placements.find(p=>p.host===id && p.displayId===d.id && p.w===d.w && p.h===d.h);
    if (attempted) Object.assign(d,position(attempted));
  }
}
function layoutError({hostId,layoutVersion,message}) {
  rememberError(message);
  const currentLocalAttempt = hostId===snapshot?.local.id && layoutVersion===submittedLayout?.version;
  if (!hostOf(hostId) || (layoutVersion<=ignoredErrorVersion && !currentLocalAttempt)) return;
  const sent=submittedLayout;
  if (sent && layoutVersion<sent.version) return;
  if (!sent && layoutVersion<snapshot.layout.version) return;
  const h=hostOf(hostId);
  if (sent && (layoutVersion===submittedVersion || currentLocalAttempt)) restoreAttempt(hostId,sent);
  layoutErrors.set(hostId,{version:layoutVersion,message});
  const count=[...layoutErrors.values()].filter(err=>err.version===layoutVersion).length;
  toast(count===1?h.name:count+' computers','Couldn’t arrange displays');
  renderCanvas(); updateButtons();
}
function revert() {
  if (applying || drag) return;
  keyMove=null;
  for (const h of hosts.values()) {
    h.locked=h.savedLock;
    for (const d of h.displays) { d.gx=d.savedX; d.gy=d.savedY; }
  }
  ignoredErrorVersion=Math.max(ignoredErrorVersion,snapshot.layout.version);
  layoutErrors.clear(); submittedLayout=null; conflicted=false;
  hideHint(); refit(); renderCanvas(); updateButtons();
}
function wireArrange() {
  $('#apply').onclick=apply; $('#revert').onclick=revert;
  canvas.onpointerdown=e=>{ if (e.target===canvas) selectHost(null); };
  document.addEventListener('keydown',e=>{
    if (e.key==='Escape' && !e.defaultPrevented && win.dataset.tab==='arrange' && !drag && !win.dataset.modal) selectHost(null);
  });
}
