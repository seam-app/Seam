const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const test = require('node:test');

const html = fs.readFileSync(path.join(__dirname, '../../ui/index.html'), 'utf8');
const note = html.match(/<p\b[^>]*\bid="diag-note"[^>]*>([^<]*)<\/p>/)?.[1] ?? '';

// What the saved file holds, and what it never holds. A person reads this before sending the file.
for (const words of [
  'Saves one file in Downloads / Seam-logs', 'timings and counters', 'the Seam version', 'the system', 'update results',
  'the kind of install folder', 'the kind of connection (LAN, tunnel, cable or Wi-Fi)',
  'which screen and edge the cursor crossed and roughly where', 'the rounded size and direction of that movement',
  'whether a mouse button was held, but not which one',
  'When Seam can identify cursor entry, it counts large movements in up to five input reports before entry and five after.',
  'No device names, addresses, keys or typed text.', 'It stays on this computer.'
]) {
  test('the Save logs note says: ' + words, () => assert.ok(note.includes(words), note));
}

test('the Save logs button is described by the note', () => {
  assert.match(html, /<button\b[^>]*\bid="diag-save"[^>]*\baria-describedby="diag-note"/);
});
