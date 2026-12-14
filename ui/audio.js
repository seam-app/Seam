/* Audio output is Space-wide. Sending is a separate local preference. */
let audioPending=false, audioMenuKey, statusKey, lastLatencyAt=-Infinity, latencyTimer;
function audioChoices() {
  return [{id:null,name:'Off'}, ...[...hosts.values()].sort(sortHosts)];
}
function renderAudio() {
  const audio=snapshot.audio || {}, choices=audioChoices(), sink=hostOf(audio.outputHost);
  $('#audio-group .note').textContent=audio.localMuteUnsupported && audio.state==='streaming'
    ? (osIcon(snapshot.local.os)==='linux'
      ? 'On Linux, this computer’s speakers stay audible while streaming.'
      : 'On Windows, this computer’s speakers may stay audible while streaming.')
    : 'Computers that send audio stay silent while streaming.';
  const localIsSink=sink && sink.id===snapshot.local.id;
  const button=$('#ao'), menu=$('#ao-menu');
  const key=JSON.stringify([snapshot.local.id,audio.outputHost,choices.map(c=>[c.id,c.name,c.os,c.online])]);
  if (key!==audioMenuKey) {
    audioMenuKey=key;
    const current=menu.querySelector('.cur')?.dataset.value;
    button.replaceChildren();
    if (sink) button.append(icon(sink.os,'os'));
    button.append(node('span','sv',sink?.name||'Off'),icon('chev','chev'));
    menu.replaceChildren();
    choices.forEach((h,i)=>{
      const item=node('li',h.id && !h.online?'offline':'');
      item.id='ao-option-'+i; item.dataset.value=h.id||'';
      item.setAttribute('role','option'); item.setAttribute('aria-selected',(audio.outputHost??null)===h.id);
      item.append(icon('check','ck'));
      if (h.id) item.append(icon(h.os,'os'));
      item.append(node('span','nm',h.name));
      if (h.id===snapshot.local.id) item.append(node('span','badge','You'));
      else if (h.id && !h.online) item.append(node('span','meta','Offline'));
      item.onclick=()=>chooseSink(h.id);
      menu.append(item); if (!i) { const line=node('hr'); line.setAttribute('role','presentation'); menu.append(line); }
    });
    if (menu.classList.contains('open')) {
      const index=choices.findIndex(c=>(c.id||'')===current);
      setCurrentOption(index<0?0:index);
    }
  }
  button.disabled=audioPending;
  const disabled=!sink || !!localIsSink, send=$('#send');
  send.disabled=disabled || audioPending || optionsPending;
  send.setAttribute('aria-disabled',send.disabled); send.setAttribute('aria-checked',!disabled && !!audio.sendEnabled);
  $('#send-row').classList.toggle('dis',disabled);
  $('#send-sub').textContent=localIsSink?'This computer plays the audio':'';
  $('#send-sub').hidden=!localIsSink;
  const status=$('#astat'), kind=audio.state==='off' && sink && !localIsSink && !audio.sendEnabled?'notSending':audio.state;
  status.hidden=!sink || !kind || kind==='off';
  const active=(audio.sources||[]).filter(s=>s.active);
  const text={
    streaming:'Streaming to '+sink?.name, receiving:'Receiving from '+active.map(s=>s.name||hostOf(s.hostId)?.name).join(', '),
    waiting:localIsSink?'Waiting for audio':'Waiting for '+sink?.name, notSending:'Not sending',
    permissionNeeded:'Needs “System Audio Recording” permission', needsUdp:'Needs UDP — check firewall', error:'Audio error'
  }[kind];
  const nextKey=JSON.stringify([status.hidden,kind,text,audio.error]);
  if (nextKey!==statusKey) {
    statusKey=nextKey; status.dataset.k=kind||''; status.replaceChildren(); lastLatencyAt=-Infinity;
    clearTimeout(latencyTimer);
    if (!status.hidden) {
      const glyph={streaming:'spkOn',receiving:'spkOn',notSending:'spkOff',permissionNeeded:'lock'}[kind]||'info';
      const image=kind==='waiting'?node('span','spinner'):icon(glyph,'ai');
      const label=node('span','at',text); label.title=text;
      if (kind==='error' && audio.error) label.append(node('small','',audio.error));
      status.append(image,label);
      if (['streaming','receiving'].includes(kind)) status.append(node('span','am'));
      if (['permissionNeeded','error'].includes(kind)) {
        const permission=kind==='permissionNeeded';
        const action=node('button','btn btn-secondary',permission?'Open Settings':'Retry');
        action.onclick=()=>audioCommand(permission?'request_audio_permission':'restart_audio');
        status.append(action);
      }
    }
  }
  const action=status.querySelector('button'); if (action) action.disabled=audioPending;
  const meta=status.querySelector('.am');
  if (meta) {
    meta.title='Estimated time from capture to playback, including network and buffering';
    const estimates=[audio.latencyMs,...active.map(s=>s.latencyMs)].filter(Number.isFinite);
    const value=estimates.length?Math.round(Math.max(...estimates))+' ms':'';
    if (meta.textContent!==value) {
      const remaining=500-(performance.now()-lastLatencyAt);
      clearTimeout(latencyTimer);
      if (remaining>0) latencyTimer=setTimeout(renderAudio,remaining);
      else { meta.textContent=value; lastLatencyAt=performance.now(); }
    }
  }
}
async function audioCommand(name,args) {
  if (audioPending) return;
  audioPending=true; renderAudio();
  try { await invoke(name,args); await refresh(); }
  catch (e) { toast(String(e)); }
  finally { audioPending=false; renderAudio(); }
}
function setCurrentOption(index) {
  const menu=$('#ao-menu'), items=[...menu.querySelectorAll('[role=option]')];
  if (!items.length) return;
  const i=(index+items.length)%items.length;
  items.forEach((option,n)=>option.classList.toggle('cur',n===i));
  menu.setAttribute('aria-activedescendant',items[i].id);
  items[i].scrollIntoView({block:'nearest'});
}
function setPicker(open) {
  const menu=$('#ao-menu'), button=$('#ao');
  button.setAttribute('aria-expanded',open); menu.classList.toggle('open',open);
  if (open) {
    menu.focus({preventScroll:true});
    const items=[...menu.querySelectorAll('[role=option]')];
    setCurrentOption(Math.max(0,items.findIndex(el=>el.getAttribute('aria-selected')==='true')));
  } else menu.removeAttribute('aria-activedescendant');
}
async function chooseSink(host) {
  setPicker(false); await audioCommand('set_audio_output_host',{host});
  if (win.dataset.tab==='settings' && document.activeElement===document.body) $('#ao').focus({preventScroll:true});
}
function wireAudio() {
  const ao=$('#ao'), menu=$('#ao-menu');
  ao.onclick=()=>setPicker(ao.getAttribute('aria-expanded')!=='true');
  ao.onkeydown=e=>{
    if (['ArrowDown','ArrowUp','Enter',' '].includes(e.key)) { e.preventDefault(); setPicker(true); }
  };
  menu.onkeydown=e=>{
    const items=[...menu.querySelectorAll('[role=option]')], cur=items.findIndex(el=>el.classList.contains('cur'));
    if (e.key==='Tab' || e.key==='Escape') {
      setPicker(false); ao.focus({preventScroll:true}); if (e.key==='Escape') e.preventDefault(); return;
    }
    if (e.key==='ArrowDown') setCurrentOption(cur+1);
    else if (e.key==='ArrowUp') setCurrentOption(cur-1);
    else if (e.key==='Home') setCurrentOption(0);
    else if (e.key==='End') setCurrentOption(items.length-1);
    else if (e.key==='Enter' || e.key===' ') chooseSink(items[cur].dataset.value||null);
    else if (e.key.length===1 && !e.ctrlKey && !e.metaKey) {
      const match=[...items.slice(cur+1),...items.slice(0,cur+1)].find(item=>item.querySelector('.nm').textContent.toLowerCase().startsWith(e.key.toLowerCase()));
      if (match) setCurrentOption(items.indexOf(match));
    } else return;
    e.preventDefault();
  };
  document.addEventListener('pointerdown',e=>{ if (!e.target.closest('.selwrap') && menu.classList.contains('open')) setPicker(false); });
  $('#send').onclick=()=>audioCommand('set_audio_send',{enabled:!snapshot.audio.sendEnabled});
}
