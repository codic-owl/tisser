// Local end-to-end checks for browser behavior and the generated Rust backend.
// Run with TISS_BIN and PLAYWRIGHT_MODULE pointing at the installed CLI and
// a local Playwright package respectively. No production endpoints are used.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn, execFileSync } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');
const { chromium, firefox } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const project = path.resolve(__dirname, '../..');
const bin = path.resolve(process.env.TISS_BIN || path.join(project, 'target/debug/tiss'));
const root = fs.mkdtempSync(path.join(os.tmpdir(), 'tisser-browser-'));
const site = path.join(root, 'browser-app');
const port = Number(process.env.TISS_BROWSER_PORT || '38362');
const origin = `http://127.0.0.1:${port}`;
const command = (args) => execFileSync(bin, args, { stdio: 'inherit' });
let server, browser;
const serverLog = process.env.TISS_BROWSER_LOG || path.join(root, 'server.log');
function write(name, data) {
  const file = path.join(site, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, data);
}
async function until(predicate, description, timeout = 120000) {
  const end = Date.now() + timeout;
  while (Date.now() < end) {
    if (server && (server.exitCode !== null || server.signalCode !== null)) throw new Error("Backend exited during " + description + "\n" + fs.readFileSync(serverLog, "utf8").slice(-5000));
    try { if (await predicate()) return; } catch (_) {}
    await delay(100);
  }
  throw new Error(`Timed out: ${description}\n${fs.readFileSync(serverLog, 'utf8').slice(-5000)}`);
}
async function ready() {
  await until(async () => (await fetch(origin + '/api/status')).ok, 'backend startup');
}
async function start(mode) {
  assert(!server);
  const log = fs.openSync(serverLog, 'a');
  server = spawn(bin, ['--site', site, mode, '--bind', `127.0.0.1:${port}`], {
    stdio: ['ignore', log, log],
    env: process.env,
  });
  fs.closeSync(log);
  await ready();
}
async function stop() {
  if (!server) return;
  const child = server;
  server = undefined;
  if (child.exitCode !== null || child.signalCode !== null) return;
  const exited = new Promise(resolve => child.once('exit', resolve));
  child.kill('SIGINT');
  await Promise.race([exited, delay(5000).then(() => {
    if (child.exitCode === null && child.signalCode === null) child.kill('SIGKILL');
  })]);
  await exited;
}
async function rebuild() {
  const result = await fetch(origin + '/api/rebuild', { method: 'POST' });
  assert.equal(result.status, 200, await result.text());
}
async function revision() {
  const response = await fetch(origin + '/_next-rust/prefetch-version.txt');
  assert.equal(response.headers.get('cache-control'), 'no-store');
  return response.text();
}
function config(shell, delayed = false) {
  write('tisser.toml', `
[cache]
enabled=true
html_max_age=${shell ? 60 : 0}
[prefetch]
enabled=true
hover=false
focus=true
max_entries=${delayed ? 3 : 1}
max_concurrent=1
ttl_seconds=${delayed ? 2 : 30}
manifest_refresh_seconds=${delayed ? 60 : 1}
revalidate_on_click=true
[security]
enabled=${!shell}
[htmx]
mode="always"
[images]
enabled=true
mode="build-time"
widths=[40]
placeholder=true
[navigation]
enabled=${shell}
`);
}
const layout = `<!doctype html><html data-next-rust-shell="test"><head><title>Test site</title></head><body><header>Shared shell<nav><a href="/about/">About</a> <a href="/other/">Other</a> <a href="/private/">Private</a></nav></header><main data-next-rust-outlet="main">{{ content }}</main></body></html>`;
const nodeSelector = '[data-next-rust-prefetch]';
async function focus(page, name) {
  await page.getByRole('link', { name, exact: true }).focus();
  await page.evaluate(() => window.__nextRustPrefetch.validate());
}
async function nativeAndFallback() {
  const native = await browser.newContext();
  const page = await native.newPage();
  const requests = [];
  page.on('request', request => requests.push(new URL(request.url()).pathname));
  await page.goto(origin);
  await page.waitForFunction(() => window.htmx?.config);
  assert(await page.evaluate(() => {
    const {allowEval,allowScriptTags,selfRequestsOnly,historyCacheSize,includeIndicatorStyles}=htmx.config;
    return !allowEval && !allowScriptTags && selfRequestsOnly && historyCacheSize===0 && !includeIndicatorStyles;
  }));
  await page.getByRole('button', {name:'Load fragment'}).click();
  await page.getByText('Hello from a statically built fragment!').waitFor();
  assert(await page.evaluate(() => HTMLScriptElement.supports('speculationrules')));
  await focus(page, 'About');
  await page.waitForFunction(() => document.querySelector('script[type=speculationrules]')?.textContent.includes('/about/'));
  await focus(page, 'Other');
  assert.equal(await page.locator(nodeSelector).count(), 1); // budget
  assert.equal(requests.filter(p => p.endsWith('/prefetch.json')).length, 1);
  await focus(page, 'Private');
  assert.equal(await page.locator(nodeSelector).count(), 1);
  assert(!requests.includes('/private/'));
  await page.getByRole('link', { name: 'About' }).click();
  await page.getByRole('heading', { name: 'One' }).waitFor();
  const navigation = await page.evaluate(() => {
    const nav = performance.getEntriesByType('navigation')[0];
    return { deliveryType: nav.deliveryType, duration: nav.duration, transferSize: nav.transferSize };
  });
  console.log('Chromium native speculation navigation', JSON.stringify(navigation));
  await native.close();

  const fallback = await browser.newContext();
  await fallback.addInitScript(() => {
    const original = HTMLScriptElement.supports.bind(HTMLScriptElement);
    HTMLScriptElement.supports = type => type === 'speculationrules' ? false : original(type);
  });
  const old = await fallback.newPage();
  const seen = [];
  old.on('request', request => seen.push(new URL(request.url()).pathname));
  await old.goto(origin);
  await focus(old, 'About');
  await old.waitForSelector('link[rel=prefetch][href="/about/"]', { state: 'attached' });
  const initial = await revision();
  write('app/about/page.html', '<h1>Two</h1>');
  await rebuild();
  assert.notEqual(await revision(), initial); // same byte length
  await focus(old, 'Other');
  await old.waitForSelector('link[rel=prefetch][href="/other/"]', { state: 'attached' });
  assert.equal(await old.locator('link[rel=prefetch][href="/about/"]').count(), 0);
  assert.equal(seen.filter(p => p.endsWith('/prefetch.json')).length, 2);
  write('app/other/metadata.json', '{"prefetch":false}');
  await rebuild();
  await old.waitForFunction(() => !document.querySelector('link[rel=prefetch][href="/other/"]'));
  await focus(old, 'Other');
  assert.equal(await old.locator(nodeSelector).count(), 0);
  await focus(old, 'Private');
  assert(!seen.includes('/private/'));
  console.log('Fallback: manifest fetched once per revision, old speculative entries retired, private paths not fetched');
  await fallback.close();

  const noJS = await browser.newContext({ javaScriptEnabled: false });
  const plain = await noJS.newPage();
  await plain.goto(origin);
  const image = plain.getByRole('img', { name: 'Example' });
  await image.waitFor();
  assert(await image.evaluate(img => img.complete && img.naturalWidth > 0));
  const background = await image.evaluate(img => getComputedStyle(img).backgroundImage);
  assert(background.includes('/_next-rust/images/'), background);
  await plain.getByRole('link', { name: 'About' }).click();
  await plain.getByRole('heading', { name: 'Two' }).waitFor();
  console.log('No-JS: real responsive image/fallback and placeholder CSS; ordinary navigation works');
  await noJS.close();
}
async function firefoxSmoke() {
  if (!process.env.TISS_FIREFOX_EXECUTABLE) return;
  const secondary = await firefox.launch({
    headless: true, executablePath: process.env.TISS_FIREFOX_EXECUTABLE
  });
  try {
    const page = await secondary.newPage();
    await page.goto(origin);
    const native = await page.evaluate(() => Boolean(HTMLScriptElement.supports?.('speculationrules')));
    await focus(page, 'About');
    await page.waitForSelector(native ? 'script[type=speculationrules]' : 'link[rel=prefetch][href="/about/"]', {state:'attached'});
    await focus(page, 'Private');
    assert.equal(await page.locator(nodeSelector).count(), 1);
    await page.getByRole('link', { name: 'About' }).click();
    await page.getByRole('heading', { name: 'Two' }).waitFor();
    console.log('Firefox', secondary.version(), native ? 'native speculation' : 'real link-prefetch fallback', 'and standard navigation passed');
  } finally {
    await secondary.close();
  }
}
async function queuedInvalidation() {
  // A native speculative request holds the only concurrent slot until TTL.
  // Ensure the delayed second candidate is revalidated before it can start.
  config(false, true);
  write('app/other/page.html', '<h1>Other</h1>');
  write('app/other/metadata.json', '{}');
  await rebuild();
  const context = await browser.newContext();
  const page = await context.newPage();
  const requests = [];
  page.on('request', request => requests.push(new URL(request.url()).pathname));
  await page.goto(origin);
  await focus(page, 'About');
  await page.waitForFunction(() => document.querySelector('script[type=speculationrules]')?.textContent.includes('/about/'));
  await focus(page, 'Other');
  assert.equal(await page.locator(nodeSelector).count(), 1);
  assert(!(await page.locator(nodeSelector).first().textContent()).includes('/other/'));
  // The publication removes static eligibility of the queued route.
  write('app/other/page.html', '{# use server #}\n<h1>Other</h1>');
  await rebuild();
  const refreshed = page.waitForResponse(r => r.url().endsWith('/prefetch-version.txt'));
  await refreshed;
  await page.waitForFunction(() => !document.querySelector('[data-next-rust-prefetch]'));
  assert(!requests.includes('/other/'));
  assert.equal(await page.locator(nodeSelector).count(), 0);
  console.log('Queued speculation: delayed dispatch revalidates a deployment before starting an outdated candidate');
  await context.close();
}
async function shellInvalidation() {
  config(true);
  await rebuild();
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.goto(origin);
  await page.evaluate(() => { window.shellMarker = 'persistent'; });
  const prefetched = page.waitForResponse(r => r.url() === origin + '/about/' && r.request().resourceType() === 'fetch');
  await focus(page, 'About');
  await prefetched;
  // A second deployment changes same-sized HTML before the 60s cache lifetime.
  write('app/about/page.html', '<h1>New</h1>');
  await rebuild();
  await page.getByRole('link', { name: 'About' }).click();
  await page.getByRole('heading', { name: 'New' }).waitFor();
  assert.equal(await page.evaluate(() => window.shellMarker), 'persistent');
  console.log('Persistent shell: stale fresh-cache prefetch invalidated before click; new output displayed without full reload');
  await context.close();
}
async function liveReload() {
  config(false);
  await start('dev');
  const page = await browser.newPage();
  await page.goto(origin);
  await page.getByRole('heading', { name: 'Home' }).waitFor();
  const versionBefore = await page.evaluate(() => fetch('/_next-rust/dev/version').then(r => r.text()));
  write('app/page.html', '<h1>Template edit</h1>');
  await page.getByRole('heading', { name: 'Template edit' }).waitFor({timeout: 30000});
  const versionAfter = await page.evaluate(() => fetch('/_next-rust/dev/version').then(r => r.text()));
  assert.notEqual(versionBefore, versionAfter);
  const code = fs.readFileSync(path.join(site, 'app/api/status/route.rs'), 'utf8');
  write('app/api/status/route.rs', code.replace('Json("ok")', 'Json("restarted")'));
  await until(async () => (await (await fetch(origin + '/api/status')).json()) === 'restarted', 'native backend automatic restart');
  await page.waitForFunction(async previous => {
    const r = await fetch('/_next-rust/dev/version');
    return r.ok && (await r.text()).split('-').slice(0,2).join('-') !== previous.split('-').slice(0,2).join('-');
  }, versionAfter, {timeout: 30000});
  console.log('Dev: browser reloaded on template edit; Rust API edited and restarted automatically');
  await page.close();
  await stop();
}
(async () => {
  try {
    command(['init','--yes','--backend','--htmx','--skip-install',site]);
    write('src/main.rs', `use tisser::{build::{Builder, BuildMode}, axum::{routing::post, http::StatusCode}};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let builder = Builder::new(env!("CARGO_MANIFEST_DIR"));
    let updater = builder.clone();
    let router = tisser::api_routes!().route("/api/rebuild", post(move || {
        let updater = updater.clone();
        async move { match updater.rebuild(BuildMode::Incremental).await {
            Ok(_) => (StatusCode::OK, "rebuilt".to_string()),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))
        }}
    }));
    tisser::cli::backend(builder, router).await
}`);
    write('app/layout.html', layout);
    write('app/page.html', '<h1>Home</h1>{{ image("/sample.png","Example") }}<button hx-get="/fragments/hello/fragment.html" hx-target="#result">Load fragment</button><p id="result"></p>');
    write('app/about/page.html', '<h1>One</h1>');
    write('app/other/page.html', '<h1>Other</h1>');
    write('app/private/page.html', '{# use server #}\n<h1>Private</h1>');
    fs.copyFileSync(path.join(project, 'public/demo/banner.png'), path.join(site, 'public/sample.png'));
    config(false);
    await start('serve');
    browser = await chromium.launch({ headless: true, args: ['--disable-background-networking'] });
    console.log('Browser version', browser.version());
    await nativeAndFallback();
    await firefoxSmoke();
    await queuedInvalidation();
    await shellInvalidation();
    await stop();
    await liveReload();
  } finally {
    if (browser) await browser.close();
    await stop();
    fs.rmSync(root, {recursive: true, force: true});
  }
})().catch(error => { console.error(error); process.exitCode = 1; });
