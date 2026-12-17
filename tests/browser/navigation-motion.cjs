// Actual browser verification of the developer-controlled View Transition policy.
// TISS_BIN and PLAYWRIGHT_MODULE may point at existing local tools.
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const http = require('node:http');
const {execFileSync} = require('node:child_process');
const {chromium} = require(process.env.PLAYWRIGHT_MODULE || 'playwright');
const bin=path.resolve(process.env.TISS_BIN || path.join(__dirname,'../../target/debug/tiss'));
const root=fs.mkdtempSync(path.join(os.tmpdir(),'tisser-motion-'));
const layout='<!doctype html><html data-next-rust-shell="motion"><head><title>Motion</title></head><body><header><a href="/next/">Next</a></header><main data-next-rust-outlet="main">{{ content }}</main></body></html>';
let dist;
const server=http.createServer((req,res)=>{
  // Serve only the generated disposable fixture, as a static deployment.
  const url=new URL(req.url,'http://127.0.0.1');
  const file=path.resolve(dist,'.'+url.pathname+(url.pathname.endsWith('/')?'index.html':''));
  if(!file.startsWith(dist+path.sep)||!fs.existsSync(file)||!fs.statSync(file).isFile()){
    res.writeHead(404);res.end();return;
  }
  res.setHeader('Content-Type',file.endsWith('.js')?'text/javascript':'text/html; charset=utf-8');
  fs.createReadStream(file).pipe(res);
});
function createSite(name,settings,home="<h1>Home</h1>"){
  const site=path.join(root,name);
  const write=(relative,data)=>{
    const file=path.join(site,relative);
    fs.mkdirSync(path.dirname(file),{recursive:true});fs.writeFileSync(file,data);
  };
  write('tisser.toml','[navigation]\nenabled=true\n'+settings+'\n');
  write('app/layout.html',layout);
  write('app/page.html',home);
  write('app/next/page.html','<h1>Next page</h1>');
  execFileSync(bin,['--site',site,'build'],{stdio:'inherit'});
  return path.join(site,'dist');
}
(async()=>{
  let browser;
  try{
    await new Promise((resolve,reject)=>{server.once('error',reject);server.listen(0,'127.0.0.1',resolve);});
    const base='http://127.0.0.1:'+server.address().port;
    browser=await chromium.launch({headless:true,args:['--disable-background-networking']});
    // Freeze initial animation callbacks to prove the history entry exists
    // before the navigation runtime reads any layout-dependent offsets.
    dist=createSite('initial-scroll','', '<h1>Home</h1><div style="height:2000px"></div>');
    const early=await browser.newContext();
    try {
      await early.addInitScript(()=>{
        const reads=[];
        const nativeRAF=window.requestAnimationFrame.bind(window),pending=[];
        for(const name of ['scrollX','scrollY']){
          const descriptor=Object.getOwnPropertyDescriptor(window,name);
          Object.defineProperty(window,name,{...descriptor,get(){
            reads.push(name);
            return descriptor.get.call(window);
          }});
        }
        window.requestAnimationFrame=callback=>{pending.push(callback);return -1;};
        window.__initialScrollReads=reads;
        window.__releaseFrames=()=>{
          window.requestAnimationFrame=nativeRAF;
          pending.splice(0).forEach(callback=>nativeRAF(callback));
        };
      });
      const page=await early.newPage();
      await page.goto(base+'/',{waitUntil:'domcontentloaded'});
      assert(await page.evaluate(()=>history.state.__nextRustNavigation.id));
      assert.equal(await page.evaluate(()=>window.__initialScrollReads.length),0,'startup forced a scroll/layout read');
      // Input may navigate before the initial animation callbacks run.
      await page.evaluate(()=>{window.__persistentHistory=true;document.querySelector('header a').click();});
      await page.waitForURL(base+'/next/');
      await page.getByRole('heading',{name:'Next page'}).waitFor();
      await page.goBack();
      await page.getByRole('heading',{name:'Home'}).waitFor();
      assert(await page.evaluate(()=>window.__persistentHistory));
      await page.evaluate(()=>window.__releaseFrames());
      await page.waitForFunction(()=>window.__initialScrollReads.length>0);
      await page.evaluate(()=>window.scrollTo(0,650));
      await page.waitForFunction(()=>scrollY===650);
      await page.evaluate(()=>{window.__persistentHistory=true;document.querySelector('header a').click();});
      await page.waitForURL(base+'/next/');
      await page.getByRole('heading',{name:'Next page'}).waitFor();
      await page.goBack();
      await page.getByRole('heading',{name:'Home'}).waitFor();
      await page.waitForFunction(()=>scrollY===650);
      assert(await page.evaluate(()=>window.__persistentHistory),'navigation lost the persistent document');
      console.log('PASS initial history before layout read, deferred scroll capture and back restoration');
    }finally{await early.close();}
    for(const [name,settings,normal,reduced] of [
      ['disabled','',0,0],
      ['enabled-default','view_transitions=true',1,1],
      ['enabled-opt-in','view_transitions=true\nrespect_reduced_motion=true',1,0],
      ['enabled-opt-out','view_transitions=true\nrespect_reduced_motion=false',1,1],
    ]){
      dist=createSite(name,settings);
      for(const [reducedMotion,expected] of [['no-preference',normal],['reduce',reduced]]){
        const ctx=await browser.newContext({reducedMotion});
        try {
          await ctx.route('**/*',r=>new URL(r.request().url()).origin===base?r.continue():r.abort());
          const page=await ctx.newPage();
          await page.goto(base+'/');
          await page.evaluate(()=>{
            if(typeof document.startViewTransition!=='function')throw Error('Browser View Transitions unavailable');
            const native=document.startViewTransition.bind(document);
            window.__motionTest={calls:0};
            document.startViewTransition=(...args)=>{
              window.__motionTest.calls++;
              return native(...args);
            };
          });
          await page.getByRole('link',{name:'Next',exact:true}).click();
          await page.getByRole('heading',{name:'Next page'}).waitFor();
          await page.waitForURL(base+'/next/');
          assert.equal(await page.evaluate(()=>window.__motionTest?.calls),expected,name+' '+reducedMotion);
          console.log('PASS',name,reducedMotion,expected?'View Transition':'ordinary persistent navigation');
        }finally{await ctx.close();}
      }
    }
  }finally{
    if(browser)await browser.close();
    await new Promise(resolve=>server.close(resolve));
    fs.rmSync(root,{recursive:true,force:true});
  }
})().catch(e=>{console.error(e);process.exitCode=1});
