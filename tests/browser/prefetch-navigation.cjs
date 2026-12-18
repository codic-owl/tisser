// Local native-server check for revision-bound prefetch and blur styles.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const net = require('node:net');
const { spawn, execFileSync } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');
const { chromium } = require(process.env.PLAYWRIGHT_MODULE || 'playwright');

const bin = path.resolve(process.env.TISS_BIN || path.join(__dirname, '../../target/debug/tiss'));
const project = path.resolve(__dirname, '../..');
const site = fs.mkdtempSync(path.join(os.tmpdir(), 'tisser-prefetch-'));
let server, browser;
function write(name, value) {
  const file = path.join(site, name);
  fs.mkdirSync(path.dirname(file), { recursive: true });
  fs.writeFileSync(file, value);
}
const build = () => execFileSync(bin, ['--site', site, 'build'], { stdio: 'inherit' });
async function start(origin) {
  server = spawn(bin, ['--site', site, 'serve', '--no-build', '--bind', new URL(origin).host], { stdio: 'inherit' });
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    if (server.exitCode !== null) throw Error('server exited');
    try { if ((await fetch(origin + '/')).ok) return; } catch {}
    await delay(100);
  }
  throw Error('server not ready');
}
async function stop() {
  const child=server;
  server=undefined;
  if (!child || child.exitCode !== null) return;
  const exited = new Promise(resolve => child.once('exit', resolve));
  child.kill('SIGINT');
  const timer=setTimeout(()=>{ if(child.exitCode===null)child.kill('SIGKILL'); },3000);
  try {await exited;} finally{clearTimeout(timer);}
}
async function port() {
  const listener = net.createServer();
  await new Promise(resolve => listener.listen(0, '127.0.0.1', resolve));
  const result = listener.address().port;
  await new Promise(resolve => listener.close(resolve));
  return result;
}
async function prefetch(page, origin, title, route) {
  const pending = page.waitForResponse(r=>r.url()===origin+route && r.request().resourceType()==='fetch');
  await page.getByRole('link',{name:title,exact:true}).focus();
  const response=await pending;
  assert.equal(response.status(),200);
  assert.match(response.headers()['x-tisser-prefetch-version'],/^[a-f0-9]{64}$/);
  await response.finished();
  await page.waitForFunction(url=>performance.getEntriesByName(url).length>0,origin+route);
}
(async()=>{
  try {
    const origin='http://127.0.0.1:'+await port();
    write('tisser.toml', `[site]
base_url="${origin}"
[cache]
enabled=true
html_max_age=0
[metadata]
enabled=true
[prefetch]
enabled=true
hover=false
focus=true
max_entries=4
manifest_refresh_seconds=5
[images]
enabled=true
auto=true
mode="build-time"
widths=[40]
placeholder=true
[navigation]
enabled=true
`);
    write('app/layout.html','<!doctype html><html data-next-rust-shell="fixture"><head><title>Fixture</title></head><body><header><a href="/article/">Article</a> <a href="/other/">Other</a> <a href="/unsafe/">Unsafe</a></header><main data-next-rust-outlet="main">{{ content }}</main></body></html>');
    write('app/page.html','<h1>Home</h1>');
    write('app/article/page.html','<h1>Article one</h1><img src="/sample.png" alt="Example"><p>Article text immediately after image.</p>');
    write('app/other/page.html','<h1>Other</h1>');
    write('app/unsafe/page.html','<h1>Unsafe</h1><link rel="stylesheet" href="/ordinary.css">');
    write('public/ordinary.css','h1{color:green}');
    fs.copyFileSync(path.join(project,'public/demo/banner.png'),path.join(site,'public/sample.png'));
    build();
    await start(origin);
    browser=await chromium.launch({headless:true,executablePath:process.env.TISS_CHROMIUM_EXECUTABLE||undefined,args:['--disable-background-networking']});
    const context=await browser.newContext();
    try {
      const page=await context.newPage(),requests=[];
      page.on('request',req=>requests.push({path:new URL(req.url()).pathname,type:req.resourceType()}));
      await page.goto(origin+'/');
      await page.evaluate(()=>{window.shellMarker='persistent';});
      await prefetch(page,origin,'Article','/article/');
      const versionsBeforeClick=requests.filter(r=>r.path.endsWith('/prefetch-version.txt')).length;
      await page.getByRole('link',{name:'Article',exact:true}).click();
      await page.getByRole('heading',{name:'Article one'}).waitFor();
      assert.equal(requests.filter(r=>r.path.endsWith('/prefetch-version.txt')).length,versionsBeforeClick,'prefetched click made a version request');
      assert.equal(await page.evaluate(()=>window.shellMarker),'persistent');
      assert.equal(requests.filter(r=>r.path==='/article/').length,1,'prefetched max-age=0 HTML re-fetched');
      assert.equal(await page.locator('head link[data-tisser-image-placeholder]').count(),1);
      assert.equal(await page.locator('main link[data-tisser-image-placeholder]').count(),0);
      await page.waitForFunction(()=>getComputedStyle(document.querySelector('main img')).backgroundImage.includes('/_next-rust/images/'));
      console.log('PASS revision-bound public HTML reused; image page keeps shell and head blur stylesheet');
      await prefetch(page,origin,'Other','/other/');
      await page.getByRole('link',{name:'Other',exact:true}).click();
      await page.getByRole('heading',{name:'Other'}).waitFor();
      assert.equal(await page.evaluate(()=>window.shellMarker),'persistent');
      assert.equal(await page.locator('head link[data-tisser-image-placeholder]').count(),0);
      assert.equal(requests.filter(r=>r.path.endsWith('/prefetch.json')).length,1);
      console.log('PASS manifest retained across shell navigation; unused placeholder removed');
      // Revisits use the retained entry instead of fetching the same page.
      const articleRequests=requests.filter(r=>r.path==='/article/').length;
      await page.getByRole('link',{name:'Article',exact:true}).click();
      await page.getByRole('heading',{name:'Article one'}).waitFor();
      assert.equal(requests.filter(r=>r.path==='/article/').length,articleRequests);
      await page.getByRole('link',{name:'Other',exact:true}).click();
      await page.getByRole('heading',{name:'Other'}).waitFor();
      const oldVersion=await page.evaluate(()=>window.__nextRustPrefetch.currentVersion());
      assert.match(oldVersion,/^[a-f0-9]{64}$/);
      await stop();
      write('app/article/page.html','<h1>Article two</h1><img src="/sample.png" alt="Example"><p>Article text immediately after image.</p>');
      build();
      await start(origin);
      await page.waitForFunction(old=>window.__nextRustPrefetch.currentVersion()!==old,oldVersion,{timeout:15000});
      await page.getByRole('link',{name:'Article',exact:true}).click();
      try {
        await page.getByRole('heading',{name:'Article two'}).waitFor({timeout:12000});
      } catch(error) {
        console.error('State after failed updated navigation', await page.evaluate(()=>({url:location.href,heading:document.querySelector('main h1')?.textContent,marker:window.shellMarker,version:window.__nextRustPrefetch?.currentVersion(),navigating:document.documentElement.hasAttribute('data-next-rust-navigating')})), requests.slice(-25));
        throw error;
      }
      assert.equal(await page.evaluate(()=>window.shellMarker),'persistent');
      console.log('PASS changed publication invalidates old prefetched HTML');
      await page.getByRole('link',{name:'Unsafe',exact:true}).click();
      await page.getByRole('heading',{name:'Unsafe'}).waitFor();
      assert.equal(await page.evaluate(()=>window.shellMarker),undefined);
      console.log('PASS arbitrary stylesheet retains native-navigation safety fallback');
    }finally{await context.close();}
    // Slow image delivery must preserve the dimensions of the article image
    // while the placeholder is already applied in the document head.
    const cold=await browser.newContext();
    try{
      const page=await cold.newPage();
      await page.route('**/_next-rust/images/**',async route=>{
        if(route.request().resourceType()==='stylesheet')await delay(350);
        if(route.request().resourceType()==='image')await delay(1300);
        await route.continue();
      });
      await page.goto(origin+'/article/',{waitUntil:'domcontentloaded'});
      const image=page.getByRole('img',{name:'Example'});
      await image.waitFor();
      const before=await image.evaluate(img=>({w:img.offsetWidth,h:img.offsetHeight,complete:img.complete}));
      assert(before.w>0 && before.h>0 && !before.complete);
      await page.waitForFunction(()=>document.querySelector('main img').complete && document.querySelector('main img').naturalWidth>0);
      const after=await image.evaluate(img=>({w:img.offsetWidth,h:img.offsetHeight}));
      assert.deepEqual(after,{w:before.w,h:before.h});
      assert.equal(await page.locator('head link[data-tisser-image-placeholder]').count(),1);
      assert.equal(await page.locator('main link[data-tisser-image-placeholder]').count(),0);
      console.log('PASS delayed image retains dimensions; no render-blocking article stylesheet');
    }finally{await cold.close();}
  }finally{
    if(browser)await browser.close();
    await stop();
    fs.rmSync(site,{recursive:true,force:true});
  }
})().catch(e=>{console.error(e);process.exitCode=1;});
