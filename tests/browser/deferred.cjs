// Verify progressive fragment loading with ordinary local responses in Chromium.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const { execFileSync } = require('node:child_process');
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const bin = path.resolve(process.env.TISS_BIN || path.join(__dirname, '../../target/debug/tiss'));
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tisser-deferred-'));
const requests = new Map();
const canceled = new Set();
const sockets = new Set();
let browser;
function write(name, text) {
  const file = path.join(root, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, text);
}
const server = http.createServer((request, response) => {
  const pathname = new URL(request.url, 'http://127.0.0.1').pathname;
  if (pathname.startsWith('/fixture/')) {
    const id = Number(pathname.split('/').pop());
    requests.set(id, response);
    response.on('close', () => { if (!response.writableEnded) canceled.add(id); });
    return;
  }
  const dist = path.join(root, 'dist');
  const file = path.resolve(dist, '.' + pathname + (pathname.endsWith('/') ? 'index.html' : ''));
  if (!file.startsWith(dist + path.sep) || !fs.existsSync(file) || !fs.statSync(file).isFile()) {
    response.writeHead(404).end(); return;
  }
  response.setHeader('Content-Type', file.endsWith('.js') ? 'text/javascript' : 'text/html; charset=utf-8');
  fs.createReadStream(file).pipe(response);
});
server.on('connection', socket => { sockets.add(socket); socket.on('close', () => sockets.delete(socket)); });
function waitFor(predicate, description) {
  return new Promise((resolve, reject) => {
    const end = Date.now() + 10000;
    function poll() {
      if (predicate()) resolve();
      else if (Date.now() > end) reject(Error('Timed out: ' + description));
      else setTimeout(poll, 20);
    }
    poll();
  });
}
function finish(id, status = 200, body = `<p>Loaded ${id}</p>`) {
  const response = requests.get(id);
  assert(response && !response.destroyed);
  response.writeHead(status, { 'Content-Type': 'text/html; charset=utf-8' });
  response.end(body);
}
(async () => {
  try {
    write('tisser.toml', '[security]\nenabled=false\n');
    write('app/page.html', '<h1>Fragments</h1>' + Array.from({length: 8}, (_, id) =>
      `<div id="fragment-${id}" data-tisser-deferred="/fixture/${id}" aria-busy="true">Loading ${id}<template data-tisser-error>Unavailable ${id}</template></div>`).join(''));
    execFileSync(bin, ['--site', root, 'build', '--nocheck'], { stdio: 'inherit' });
    await new Promise((resolve, reject) => { server.once('error', reject); server.listen(0, '127.0.0.1', resolve); });
    browser = await chromium.launch({headless: true, args: ['--disable-background-networking']});
    const page = await browser.newPage();
    await page.goto(`http://127.0.0.1:${server.address().port}/`, { waitUntil: 'domcontentloaded' });
    await waitFor(() => requests.size === 4, 'four active requests');
    assert.deepEqual([...requests.keys()].sort(), [0, 1, 2, 3]);
    await page.evaluate(() => { document.querySelector('#fragment-0').remove(); document.querySelector('#fragment-6').remove(); });
    await waitFor(() => canceled.has(0) && requests.has(4), 'abort detached active node and advance queue');
    finish(1); finish(2, 503); finish(3); finish(4);
    await waitFor(() => requests.has(5) && requests.has(7), 'remaining connected fragments');
    assert(!requests.has(6));
    finish(5); finish(7);
    await page.waitForFunction(() => !Array.from(document.querySelectorAll('[data-tisser-deferred]')).some(node => node.hasAttribute('aria-busy')));
    for (const id of [1, 3, 4, 5, 7]) assert.equal(await page.locator(`#fragment-${id}`).innerText(), `Loaded ${id}`);
    assert.equal(await page.locator('#fragment-2').innerText(), 'Unavailable 2');
    console.log('PASS fragment concurrency, detached cancellation, queue continuation and ordinary error fallback');
  } finally {
    if (browser) await browser.close();
    for (const socket of sockets) socket.destroy();
    await new Promise(resolve => server.close(resolve));
    fs.rmSync(root, {recursive:true, force:true});
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
