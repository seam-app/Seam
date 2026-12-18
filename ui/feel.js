'use strict';
/* Settings, "Input from other computers": pointer speed, scroll speed and scroll direction for
   the mouse or touchpad of another computer while it controls this one. Local to this computer
   (options.feel); the engine applies it where the input arrives. */
const FEEL_DEFAULT = {pointerSpeed:100, scrollSpeed:100, reverseWheel:false, reverseTouchpad:false};
// What the user has just chosen and the engine has not confirmed yet. Arrow keys change a slider
// faster than a round trip, and a snapshot that arrives meanwhile must not pull it back.
let feelWanted = null, feelTimer, feelSending = false;
const feelGroup = $('#feel-group');
const feelSliders = [...feelGroup.querySelectorAll('input[type=range]')];
const feelSwitches = [...feelGroup.querySelectorAll('[data-feel][role=switch]')];
const feelShown = () => ({...FEEL_DEFAULT, ...snapshot?.options.feel, ...feelWanted});

function showSpeed(slider, percent) {
  if (Number(slider.value) !== percent) slider.value = percent;
  slider.setAttribute('aria-valuetext', percent === 100 ? '100%, normal' : percent+'%');
  slider.style.setProperty('--p', (percent-slider.min)/(slider.max-slider.min));
  slider.nextElementSibling.textContent = percent+'%';
}
function renderFeel(options) {
  feelGroup.hidden = !options.feel;
  if (!options.feel) return;
  const feel = feelShown();
  for (const slider of feelSliders) if (slider.dataset.drag !== '1') showSpeed(slider, feel[slider.dataset.feel]);
  for (const el of feelSwitches) el.setAttribute('aria-checked', feel[el.dataset.feel]);
  $('#feel-reset').hidden = Object.keys(FEEL_DEFAULT).every(key => feel[key] === FEEL_DEFAULT[key]);
}
function chooseFeel(patch, wait = 0) {
  feelWanted = {...feelWanted, ...patch};
  renderFeel(snapshot.options);
  clearTimeout(feelTimer);
  feelTimer = setTimeout(sendFeel, wait);
}
async function sendFeel() {
  if (!feelWanted || feelSending) return;
  // Another setting is being saved: this one follows it.
  if (optionsPending || audioPending) { feelTimer = setTimeout(sendFeel, 60); return; }
  const sent = feelWanted;
  feelSending = true;
  try { await setOption('feel', feelShown()); }
  finally {
    feelSending = false;
    if (feelWanted === sent) feelWanted = null; else feelTimer = setTimeout(sendFeel, 0);
    renderFeel(snapshot.options);
  }
}
for (const slider of feelSliders) {
  // While the slider is dragged only the number changes. The new speed starts when it is let go,
  // because the hand on the slider may be the one whose speed it sets.
  slider.oninput = () => { slider.dataset.drag = '1'; showSpeed(slider, Number(slider.value)); };
  slider.onchange = () => {
    delete slider.dataset.drag;
    chooseFeel({[slider.dataset.feel]: Number(slider.value)}, 150);
  };
  // A drag that ends where it began is no change.
  slider.onpointerup = slider.onblur = () => { delete slider.dataset.drag; };
}
for (const el of feelSwitches) el.onclick = () => chooseFeel({[el.dataset.feel]: !feelShown()[el.dataset.feel]});
$('#feel-reset').onclick = () => {
  // The button goes away with the last change; keep the keyboard where it was.
  feelSliders[0].focus({preventScroll:true});
  chooseFeel(FEEL_DEFAULT);
};
