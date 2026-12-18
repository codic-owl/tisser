(() => {
  'use strict';
  const settings = /*__NAV_SETTINGS__*/ {};
  const root = document.documentElement;
  const shell = root.dataset.nextRustShell;
  const shellHash = root.dataset.nextRustShellHash;
  if (!shell || !shellHash || document.querySelector('base') || !window.fetch || !window.DOMParser || !history.pushState) return;
  const outletSelector = '[data-next-rust-outlet]';
  const stateKey = '__nextRustNavigation';
  const currentOutlets = () => outlets(document);
  const parser = new DOMParser();
  let renderedUrl = new URL(location.href);
  let serial = 0;
  let active;
  let scrollTimer;
  let mutating = false;
  const prefetched = new Map();
  const positions = new Map();
  let entryCounter=0;
  const newEntry=()=>Date.now().toString(36)+'-'+(++entryCounter)+'-'+Math.random().toString(36).slice(2);
  let renderedEntry=history.state?.[stateKey]?.id || newEntry();

  function outlets(doc) {
    const entries = new Map();
    for (const el of doc.querySelectorAll(outletSelector)) {
      const key = el.dataset.nextRustOutlet;
      if (!key || entries.has(key) || el.parentElement?.closest(outletSelector)) return null;
      entries.set(key, el);
    }
    return entries.size ? entries : null;
  }
  function managed(node) {
    if (node.tagName === 'TITLE') return true;
    if (node.tagName === 'META') {
      if(node.hasAttribute('http-equiv') || node.hasAttribute('charset')) return false;
      const name = (node.getAttribute('name') || '').toLowerCase();
      const property = (node.getAttribute('property') || '').toLowerCase();
      return ['description','robots','googlebot','bingbot','keywords','author','theme-color'].includes(name)
        || name.startsWith('twitter:') || property.startsWith('og:');
    }
    if (node.tagName === 'LINK') return ['canonical','alternate','icon','apple-touch-icon'].includes((node.getAttribute('rel') || '').toLowerCase());
    return node.tagName === 'SCRIPT' && !node.hasAttribute('src') && (node.getAttribute('type') || '').toLowerCase() === 'application/ld+json';
  }
  function placeholderStyle(node) {
    return node.tagName==='LINK' && node.hasAttribute('data-tisser-image-placeholder') &&
      node.getAttribute('rel')==='stylesheet' && node.attributes.length===3 &&
      /^\/_next-rust\/images\/[a-f0-9]{64}\.css$/.test(node.getAttribute('href')||'');
  }
  function syncPlaceholderStyles(doc) {
    const wanted=new Set([...doc.head.children].filter(placeholderStyle).map(n=>n.getAttribute('href')));
    for(const node of [...document.head.children].filter(placeholderStyle)){
      const href=node.getAttribute('href');
      if(wanted.has(href))wanted.delete(href);
      else node.remove();
    }
    for(const href of wanted){
      const link=document.createElement('link');
      link.rel='stylesheet';
      link.setAttribute('href',href);
      link.setAttribute('data-tisser-image-placeholder','');
      document.head.append(link);
    }
  }
  function resources(doc,base) {
    return [...doc.head.children].filter(n => !managed(n) && !placeholderStyle(n) && !n.hasAttribute('data-next-rust-prefetch')).map(n=>{
      const resolved=[];
      for(const name of ['src','href']){
        if(n.hasAttribute(name)){try{resolved.push(new URL(n.getAttribute(name),base).href);}catch{resolved.push(String(base));}}
      }
      // Relative CSS/preload URLs can depend on the original document URL.
      if(n.hasAttribute('imagesrcset'))resolved.push(String(base));
      if(n.tagName==='STYLE' && /url\s*\(|@import/i.test(n.textContent))resolved.push(String(base));
      return n.outerHTML+'\0'+resolved.join('\0');
    }).join('\0');
  }
  const authoredResources = resources(document,location.href);
  function safeOutlet(el) {
    if (el.querySelector('script,base,meta,style,link,object,embed,iframe[srcdoc]')) return false;
    // Active inline behavior requires a real document load. This also avoids
    // invoking route-specific inline scripts or handlers in a retained shell.
    for (const node of el.querySelectorAll('*')) {
      for (const attr of node.attributes) {
        if (/^on/i.test(attr.name) || (['href','src','action','formaction','xlink:href'].includes(attr.name.toLowerCase())
          && attr.value.replace(/[\u0000-\u0020]/g,'').toLowerCase().startsWith('javascript:'))) return false;
      }
    }
    return true;
  }
  function compatible(doc,url) {
    if (doc.documentElement.dataset.nextRustShell !== shell ||
        doc.documentElement.dataset.nextRustShellHash !== shellHash || doc.querySelector('base') ||
        resources(doc,url) !== authoredResources) return false;
    const old = currentOutlets(), next = outlets(doc);
    return !!old && !!next && old.size === next.size && [...old.keys()].every(k => next.has(k) && safeOutlet(next.get(k)));
  }
  function excluded(path) {
    return (settings.exclude || []).some(p => p.endsWith('/*') ? path === p.slice(0,-2) || path.startsWith(p.slice(0,-1)) : path === p);
  }
  function candidate(link) {
    if (!link?.matches?.('a[href]') || link.hasAttribute('download') ||
        link.hasAttribute('data-no-navigation') || link.dataset.navigation === 'false' ||
        ['ping','referrerpolicy','attributionsrc'].some(name=>link.hasAttribute(name)) ||
        (link.target && link.target.toLowerCase() !== '_self') ||
        /(?:^|\s)(?:external|noreferrer)(?:\s|$)/i.test(link.rel || '')) return null;
    if (settings.mode === 'opt-in' && !link.hasAttribute('data-navigation')) return null;
    if (link.closest('[hx-boost="true"],[data-hx-boost="true"],[data-no-navigation]') ||
        [...link.attributes].some(a => /^(?:data-)?hx-/i.test(a.name))) return null;
    let url;
    try { url = new URL(link.href, location.href); } catch { return null; }
    if (url.origin !== location.origin || url.username || url.password ||
        !['http:','https:'].includes(url.protocol) || excluded(url.pathname) ||
        /\.(?:pdf|zip|epub|mp3|mp4|jpg|jpeg|png|webp|svg|gif|ico|css|js|json|xml|txt)$/i.test(url.pathname)) return null;
    if (url.pathname === renderedUrl.pathname && url.search === renderedUrl.search) return null;
    return url;
  }
  function cacheable(response) {
    const cc = response.headers.get('cache-control') || '';
    return !/(?:^|,)\s*(?:no-store|private)(?:\s*[=,]|\s*$)/i.test(cc);
  }
  function reusableVary(response) {
    const vary=response.headers.get('vary')||'';
    return vary.split(',').map(v=>v.trim().toLowerCase()).filter(Boolean).every(v=>v==='accept-encoding'||v==='accept');
  }
  function freshSeconds(response) {
    const cc = response.headers.get('cache-control') || '';
    if (!cacheable(response) || !reusableVary(response) || /(?:^|,)\s*no-cache(?:\s*[=,]|\s*$)/i.test(cc)) return 0;
    const date=Date.parse(response.headers.get('date')||'');
    if(!Number.isFinite(date))return 0;
    const age = Number(response.headers.get('age') || 0);
    const currentAge=Math.max(0,Number.isFinite(age)?age:0,(Date.now()-date)/1000);
    const max = Number(cc.match(/(?:^|,)\s*max-age\s*=\s*(\d+)/i)?.[1] || 0);
    return Math.max(0,max-currentAge);
  }
  function policies(response) {
    // A retained document cannot adopt a new response-level security policy.
    return ['content-security-policy','content-security-policy-report-only','cross-origin-opener-policy',
      'cross-origin-embedder-policy','permissions-policy','referrer-policy','x-frame-options',
      'content-disposition'].some(h => response.headers.has(h));
  }
  function keyFor(url) { const u = new URL(url,location.href);u.hash='';return u.href; }
  async function load(url, signal, limit = settings.max_document_bytes, prefetch = false) {
    const response = await fetch(keyFor(url), {credentials:'same-origin',cache:'no-cache',redirect:'manual',headers:{Accept:'text/html'},signal});
    const final = new URL(response.url || url, location.href);
    if (response.status !== 200 || response.redirected || final.origin !== location.origin ||
        !/^text\/html(?:\s*;|$)/i.test(response.headers.get('content-type') || '') ||
        policies(response) || (prefetch && !reusableVary(response)) || (!cacheable(response) && (prefetch || !settings.allow_no_store))) {
      await response.body?.cancel().catch(()=>{});
      return null;
    }
    const decoder = new TextDecoder('utf-8',{fatal:true});
    const reader = response.body?.getReader();
    if (!reader) return null;
    let bytes=0, html='';
    try {
      for (;;) {
        const {value,done} = await reader.read();
        if (done) break;
        bytes += value.byteLength;
        if (bytes > limit) { await reader.cancel(); return null; }
        html += decoder.decode(value,{stream:true});
      }
      html += decoder.decode();
    } finally { reader.releaseLock(); }
    const doc = parser.parseFromString(html,'text/html');
    if (!compatible(doc,url)) return null;
    const cc=response.headers.get('cache-control')||'';
    const version=response.headers.get('x-tisser-prefetch-version');
    // This token is emitted only for verified public static HTML served from
    // a pinned Tisser publication. Explicit no-cache/private/no-store rules
    // still require ordinary HTTP behavior.
    const publication=/(?:^|,)\s*public(?:\s*,|\s*$)/i.test(cc)
        && !/(?:^|,)\s*no-cache(?:\s*[=,]|\s*$)/i.test(cc)
        && /^[a-f0-9]{64}$/.test(version||'') ? version : null;
    return {doc,bytes,expires:Date.now()+freshSeconds(response)*1000,publication};
  }
  function removePrefetch(key) {
    const item=prefetched.get(key);
    if (item) { item.controller.abort();prefetched.delete(key); }
  }
  function prunePrefetch() {
    for (const [key,item] of prefetched) if (item.done && item.expires <= Date.now()) removePrefetch(key);
  }
  function prefetch(link,budget) {
    const url=candidate(link);
    if (!url) return null;
    prunePrefetch();
    const key=keyFor(url);
    const prior=prefetched.get(key);
    if (prior) {
      prefetched.delete(key);prefetched.set(key,prior);
      return {promise:prior.promise,cancel:()=>{}};
    }
    const maxEntries=Math.min(64,Math.max(1,budget.maxEntries||8));
    const maxTotal=Math.min(64*1024*1024,budget.maxTotal||8*1024*1024);
    const maxBytes=Math.min(settings.max_document_bytes,budget.bytes||settings.max_document_bytes,maxTotal);
    // Retain completed pages across shell navigations, evicting the oldest
    // reusable entry before requesting another. Do not evict an active fetch.
    const exceedsBudget=()=>prefetched.size>=maxEntries || [...prefetched.values()].reduce((sum,i)=>sum+i.reserved,0)+maxBytes>maxTotal;
    while(exceedsBudget()){
      const oldest=[...prefetched].find(([,entry])=>entry.done);
      if(!oldest)return null;
      removePrefetch(oldest[0]);
    }
    const controller=new AbortController();
    const deadline=Date.now()+budget.ttl*1000;
    const entry={controller,reserved:maxBytes,done:false,expires:0,version:budget.version};
    const timer=setTimeout(()=>controller.abort(),settings.timeout_ms);
    entry.promise=load(url,controller.signal,maxBytes,true).then(result=>{
      entry.done=true;
      if (!result || (result.publication && budget.version && result.publication!==budget.version)) {
        if(prefetched.get(key)===entry)prefetched.delete(key);return null;
      }
      entry.reserved=result.bytes;
      // A matching publication can use the bounded client cache until its
      // background revision check invalidates it. External responses without
      // that proof still use ordinary HTTP freshness.
      entry.expires=result.publication && result.publication===budget.version
        ? deadline : Math.min(result.expires,deadline);
      if(entry.expires<=Date.now() && prefetched.get(key)===entry)prefetched.delete(key);
      return result;
    }).catch(()=>{if(prefetched.get(key)===entry)prefetched.delete(key);return null;}).finally(()=>clearTimeout(timer));
    prefetched.set(key,entry);
    return {promise:entry.promise,cancel:()=>{if(prefetched.get(key)===entry)removePrefetch(key);}};
  }
  window.__nextRustNavigation={prefetch,invalidatePrefetch:()=>{for(const key of prefetched.keys())removePrefetch(key);},syncUrl:()=>{
    if(!mutating && location.pathname===renderedUrl.pathname){renderedUrl=new URL(location.href);saveScroll();}
  }};
  function rememberScroll() {
    if(mutating)return;
    positions.delete(renderedEntry);
    positions.set(renderedEntry,{x:scrollX,y:scrollY});
    if(positions.size>128)positions.delete(positions.keys().next().value);
  }
  function saveScroll() {
    if (mutating || location.pathname!==renderedUrl.pathname || location.search!==renderedUrl.search) return;
    rememberScroll();
    try { history.replaceState({...history.state,[stateKey]:{id:renderedEntry,x:scrollX,y:scrollY}},'',location.href); } catch {}
  }
  function event(name,detail,cancelable=false) {
    return document.dispatchEvent(new CustomEvent('next-rust:navigation:'+name,{detail,cancelable}));
  }
  function native(url,pop) {
    if (pop) location.replace(url.href);
    else location.assign(url.href);
  }
  const routeRequests=new Set();
  document.addEventListener('htmx:beforeRequest',e=>{
    const xhr=e.detail?.xhr;
    const old=currentOutlets();
    const source=e.detail?.elt||e.target,target=e.detail?.target;
    if(!xhr||!old||![...old.values()].some(el=>(source instanceof Node&&el.contains(source))||(target instanceof Node&&el.contains(target))))return;
    routeRequests.add(xhr);
    xhr.addEventListener('loadend',()=>routeRequests.delete(xhr),{once:true});
    queueMicrotask(()=>{if(e.defaultPrevented)routeRequests.delete(xhr);});
  });
  function cleanRoute(old){
    for(const xhr of routeRequests){try{xhr.abort();}catch{}}
    routeRequests.clear();
    if(window.htmx?.swap){
      for(const el of old.values())window.htmx.swap(el,'',{swapStyle:'innerHTML',swapDelay:0,settleDelay:0,transition:false,ignoreTitle:true});
    }
  }
  function cancelActive(){
    if(active){++serial;active.abort();active=undefined;root.removeAttribute('data-next-rust-navigating');}
  }
  function updateHead(doc) {
    for (const node of [...document.head.children]) if (managed(node)) node.remove();
    for (const node of [...doc.head.children]) if (managed(node)) document.head.append(document.importNode(node,true));
    document.title=doc.title;
  }
  function scrollAndFocus(url,pop,position) {
    let target;
    if (url.hash) { try {target=document.getElementById(decodeURIComponent(url.hash.slice(1)));} catch {} }
    if (pop && position) window.scrollTo(position.x||0,position.y||0);
    else if (target) target.scrollIntoView();
    else window.scrollTo(0,0);
    if (!pop) {
      target ||= currentOutlets()?.values().next().value;
      if(target?.focus){
        const added=!target.hasAttribute('tabindex');
        if(added)target.setAttribute('tabindex','-1');
        target.focus({preventScroll:true});
        if(added)target.addEventListener('blur',()=>target.removeAttribute('tabindex'),{once:true});
      }
    }
  }
  async function navigate(url,pop=false,position=null,targetEntry=null) {
    const id=++serial;
    active?.abort();
    const controller=new AbortController();active=controller;
    root.setAttribute('data-next-rust-navigating','');
    if (!pop) saveScroll();
    const timer=setTimeout(()=>controller.abort(),settings.timeout_ms);
    try {
      prunePrefetch();
      const key=keyFor(url);
      let checkedVersion=null;
      if(prefetched.has(key) && window.__nextRustPrefetch) {
        const api=window.__nextRustPrefetch;
        // Older stable scripts do not have the new client-cache API.
        if(api.revalidateOnClick===false && api.currentVersion){
          checkedVersion=api.currentVersion();
        }else{
          checkedVersion=await (api.version ? api.version() : api.validate().then(ok=>ok?'legacy':null));
        }
        if(id!==serial)return;
        if(controller.signal.aborted){native(url,pop);return;}
        if(!checkedVersion)removePrefetch(key);
      }
      const item=prefetched.get(key);
      let fetched=item?await item.promise:null;
      if(fetched && (prefetched.get(key)!==item || item.expires<=Date.now() ||
          (item.version && item.version!==checkedVersion)))fetched=null;
      if(item && prefetched.get(key)===item){
        if(fetched){prefetched.delete(key);prefetched.set(key,item);}
        else removePrefetch(key);
      }
      if(id!==serial)return;
      if (!fetched) fetched=await load(url,controller.signal);
      if (id!==serial) return;
      if (!fetched || controller.signal.aborted) {native(url,pop);return;}
      const doc=fetched.doc;
      if (!compatible(doc,url)) {native(url,pop);return;}
      const old=currentOutlets(), incoming=outlets(doc);
      const detail={from:renderedUrl.href,to:url.href,popstate:pop,outlets:[...old.values()]};
      let committed=false,rejected=false;
      const commit=()=>{
        if(id!==serial)return;
        if(!event('before',detail,true)){rejected=true;return;}
        if(id!==serial)return;
        mutating=true;
        try{
          cleanRoute(old);
          if(!pop){targetEntry=newEntry();history.pushState({[stateKey]:{id:targetEntry,x:0,y:0}},'',url.href);}
          renderedEntry=targetEntry || renderedEntry;
          // Only content-addressed generated blur styles can vary between
          // otherwise compatible documents. Their rules do not affect layout.
          syncPlaceholderStyles(doc);
          // Relative resource URLs are resolved against the new route.
          for(const [name,el] of old)el.replaceChildren(...[...incoming.get(name).childNodes].map(n=>document.importNode(n,true)));
          updateHead(doc);
          renderedUrl=new URL(location.href);
          committed=true;
        }finally{mutating=false;}
      };
      if(settings.view_transitions && document.startViewTransition &&
          (!settings.respect_reduced_motion || !matchMedia('(prefers-reduced-motion: reduce)').matches)) {
        const transition=document.startViewTransition(commit);
        await transition.updateCallbackDone;
      }else commit();
      if(id!==serial)return;
      if(rejected){native(url,pop);return;}
      if(!committed)return;
      for(const el of old.values()) window.htmx?.process?.(el);
      event('after',{...detail,outlets:[...old.values()]});
      scrollAndFocus(url,pop,position);
      saveScroll();
    }catch{
      if(id===serial) native(url,pop || location.href===url.href);
    }finally{
      clearTimeout(timer);
      if(id===serial){root.removeAttribute('data-next-rust-navigating');active=undefined;}
    }
  }
  // Install the history entry immediately, but let the browser lay out the
  // initial document before reading scroll offsets. Incoming navigation still
  // saves the actual position synchronously.
  const initialEntry=renderedEntry;
  try {
    history.scrollRestoration='manual';
    if(!history.state?.[stateKey]?.id)
      history.replaceState({...history.state,[stateKey]:{id:initialEntry,x:0,y:0}},'',location.href);
  } catch {}
  requestAnimationFrame(()=>requestAnimationFrame(()=>{
    if(renderedEntry===initialEntry)saveScroll();
  }));
  document.addEventListener('click',e=>{
    if(e.defaultPrevented || e.button!==0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey)return;
    const link=e.target instanceof Element?e.target.closest('a[href]'):null;
    const url=candidate(link);
    if(!url){
      if(link && !link.hasAttribute('download') && (!link.target||link.target.toLowerCase()==='_self'))cancelActive();
      return;
    }
    e.preventDefault();
    navigate(url);
  });
  addEventListener('popstate',e=>{
    const url=new URL(location.href);
    // Capture the old document's latest position even when popstate has
    // already changed the address bar. Manual restoration keeps that view.
    rememberScroll();
    const target=e.state?.[stateKey];
    const targetPosition=positions.get(target?.id)||target;
    if(url.pathname===renderedUrl.pathname && url.search===renderedUrl.search) {
      cancelActive();
      renderedUrl=url;renderedEntry=target?.id||newEntry();
      scrollAndFocus(url,true,targetPosition);saveScroll();
      return;
    }
    if(!target?.id || excluded(url.pathname)){cancelActive();native(url,true);return;}
    navigate(url,true,targetPosition,target.id);
  });
  addEventListener('hashchange',()=>{
    if(location.pathname===renderedUrl.pathname&&location.search===renderedUrl.search) {
      cancelActive();
      const url=new URL(location.href);
      if(url.href!==renderedUrl.href){renderedEntry=newEntry();renderedUrl=url;}
      saveScroll();
    }
  });
  addEventListener('scroll',()=>{
    rememberScroll();
    if(scrollTimer)return;
    scrollTimer=setTimeout(()=>{scrollTimer=undefined;saveScroll();},100);
  },{passive:true});
  addEventListener('pagehide',()=>{cancelActive();saveScroll();for(const key of prefetched.keys())removePrefetch(key);});
})();
