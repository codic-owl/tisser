/* Progressive prefetch for static links; normal navigation is always native. */
(() => {
  const settings = /*__PREFETCH_SETTINGS__*/ {};
  const connection = navigator.connection;
  if ((settings.respect_save_data && connection?.saveData) || (settings.skip_slow_connections && /(^|-)2g$/.test(connection?.effectiveType || ''))) return;
  if (!settings.hover && !settings.focus && !settings.viewport) return;
  let manifestPromise;
  let lastVerified=0;
  let allowed;
  let sizes;
  let totalBytes = 0;
  let liveUntil = 0;
  const queued = new Map();
  const pending = new Map();
  const hoverTimers = new Map();
  const active = new Map();
  const started = new Set();
  const selector = settings.mode === 'opt-in' ? 'a[href][data-prefetch]' : 'a[href]';
  const nativeRules = HTMLScriptElement.supports?.('speculationrules');
  let manifest;
  function clearIntents() {
    queued.clear();
    // Clear maps before cancelling so completion callbacks cannot drain a stale queue.
    const handles=[...active.values()];
    active.clear();started.clear();totalBytes=0;
    for (const handle of handles) handle.remove();
    document.head.querySelectorAll('[data-next-rust-prefetch]').forEach(node=>node.remove());
  }
  function clearSpeculation() {
    clearIntents();liveUntil=0;lastVerified=0;
    window.__nextRustNavigation?.invalidatePrefetch?.();
  }
  async function request(path, controller) {
    const response=await fetch(path,{credentials:'same-origin',cache:'no-store',signal:controller.signal});
    if(!response.ok)throw new Error('Prefetch manifest unavailable');
    return response;
  }
  function getManifest() {
    if(manifestPromise)return manifestPromise;
    const controller=new AbortController();
    const timeout=setTimeout(()=>controller.abort(),3000);
    const promise=(async()=>{
      try {
        const readVersion=()=>request('/_next-rust/prefetch-version.txt',controller).then(response=>response.text());
        const readManifest=()=>request('/_next-rust/prefetch.json',controller).then(response=>response.json());
        // Initial intent has no local manifest: fetch both concurrently and
        // accept only matching publication versions.
        const [version,initial]=manifest ? [await readVersion(),null] : await Promise.all([readVersion(),readManifest()]);
        if(manifest?.version===version){lastVerified=Date.now();return manifest;}
        clearSpeculation();manifest=undefined;allowed=undefined;sizes=undefined;
        const value=initial??await readManifest();
        // Reject a publication racing these two requests, or a policy change
        // that requires the next document to load an updated script.
        if(value.version!==version || !Array.isArray(value.routes) ||
          Object.keys(settings).some(key=>value[key]!==settings[key]))return null;
        manifest=value;allowed=new Set(value.routes);sizes=value.sizes||{};lastVerified=Date.now();
        return value;
      }catch{
        clearSpeculation();manifest=undefined;allowed=undefined;sizes=undefined;
        return null;
      }finally{
        clearTimeout(timeout);
        controller.abort();
        if(manifestPromise===promise)manifestPromise=undefined;
      }
    })();
    manifestPromise=promise;
    return promise;
  }
  window.__nextRustPrefetch={
    validate:async()=>Boolean(await getManifest()),
    version:async()=>(await getManifest())?.version||null,
    currentVersion:()=>manifest?.version||null,
    revalidateOnClick:settings.revalidate_on_click!==false
  };
  setInterval(()=>{
    if(Date.now()<liveUntil && !document.hidden)getManifest();
  },settings.manifest_refresh_seconds*1000);
  document.addEventListener('visibilitychange',()=>{
    if(!document.hidden && Date.now()<liveUntil)getManifest();
  });

  function candidate(link) {
    if (!link?.matches?.(selector) || link.dataset.prefetch === 'false' || link.hasAttribute('download') || link.target && link.target.toLowerCase() !== '_self') return null;
    if (['post','put','patch','delete','get'].some(method => link.hasAttribute(`hx-${method}`) || link.hasAttribute(`data-hx-${method}`))) return null;
    let url;
    try { url = new URL(link.href, location.href); } catch { return null; }
    if (url.origin !== location.origin || url.username || url.password || url.search || url.hash || !['http:','https:'].includes(url.protocol)) return null;
    const normalize = path => path === '/' ? '/' : settings.trailing_slash ? (path.endsWith('/') ? path : `${path}/`) : path.replace(/\/$/, '');
    const canonical = normalize(url.pathname);
    const current = normalize(location.pathname);
    if (canonical === current) return null;
    return { path: url.pathname, key: canonical };
  }

  async function schedule(link, cause) {
    const c = candidate(link);
    if (!c) return;
    const token = Symbol();
    const prior = pending.get(c.key);
    if (prior && prior.cause !== 'hover') return;
    pending.set(c.key, {token, cause});
    const current = manifest && Date.now()-lastVerified<settings.manifest_refresh_seconds*1000
      ? manifest : await getManifest();
    if (pending.get(c.key)?.token !== token) return;
    pending.delete(c.key);
    if (!current || !allowed?.has(c.key) || started.has(c.key) || queued.has(c.key) || !link.isConnected || candidate(link)?.key !== c.key) return;
    if (started.size + queued.size >= settings.max_entries) return;
    queued.set(c.key, {link, cause, path:c.path});
    drain(current.version);
  }
  function drain(verifiedVersion) {
    if (!manifest || !queued.size || active.size >= settings.max_concurrent || started.size >= settings.max_entries) return;
    // An intent has just checked the revision, but delayed dispatch from a
    // load/expiry callback must revalidate before starting any queued request.
    if (verifiedVersion !== manifest.version || manifestPromise) {
      getManifest().then(current=>{if(current)drain(current.version);});
      return;
    }
    while (queued.size && active.size < settings.max_concurrent && started.size < settings.max_entries) {
      const [key, item] = queued.entries().next().value;
      queued.delete(key);
      if (!allowed.has(key) || !item.link.isConnected || candidate(item.link)?.key !== key || started.has(key)) continue;
      const bytes = Number(sizes[key]);
      if (!Number.isFinite(bytes) || bytes < 0) continue;
      if (settings.max_total_bytes && totalBytes + bytes > settings.max_total_bytes) continue;
      totalBytes += bytes;
      started.add(key);
      liveUntil=Math.max(liveUntil,Date.now()+settings.ttl_seconds*1000);
      const nav = window.__nextRustNavigation?.prefetch(item.link, {
        bytes, version:verifiedVersion, maxEntries:settings.max_entries,maxTotal:settings.max_total_bytes,ttl:settings.ttl_seconds
      });
      if (nav) {
        const handle={remove:nav.cancel};
        active.set(key,handle);
        const expire=()=>{handle.remove();if(active.get(key)===handle){active.delete(key);drain();}};
        nav.promise.finally(()=>{if(active.get(key)===handle){active.delete(key);drain();}});
        setTimeout(expire,settings.ttl_seconds*1000);
        continue;
      }
      const node = document.createElement(nativeRules ? 'script' : 'link');
      node.setAttribute('data-next-rust-prefetch','');
      if (nativeRules) {
        node.type = 'speculationrules';
        node.textContent = JSON.stringify({prefetch:[{source:'list', urls:[item.path], eagerness:'immediate'}]});
      } else {
        node.rel = 'prefetch';
        node.as = 'document';
        node.href = item.path;
      }
      const expire = () => { node.remove(); if (active.get(key) === node) {active.delete(key);drain();} };
      active.set(key, node);
      if (!nativeRules) {
        node.addEventListener('load', () => { if(active.get(key)===node){active.delete(key);drain();} }, {once:true});
        node.addEventListener('error', expire, {once:true});
      }
      setTimeout(expire, settings.ttl_seconds * 1000);
      document.head.append(node);
    }
  }
  function eventLink(event) { return event.target instanceof Element ? event.target.closest(selector) : null; }
  function stayedInside(link,event) { return event.relatedTarget instanceof Node && link.contains(event.relatedTarget); }
  if (settings.hover) {
    document.addEventListener('pointerover', event => {
      const link=eventLink(event);const c=candidate(link);
      if (!c || stayedInside(link,event) || hoverTimers.has(c.key)) return;
      const timer=setTimeout(()=>{hoverTimers.delete(c.key);schedule(link,'hover');},settings.hover_delay_ms);
      hoverTimers.set(c.key,timer);
    }, {passive:true});
    document.addEventListener('pointerout', event => {
      const link=eventLink(event);const c=candidate(link);
      if (!c || stayedInside(link,event)) return;
      clearTimeout(hoverTimers.get(c.key));hoverTimers.delete(c.key);
      if(pending.get(c.key)?.cause==='hover')pending.delete(c.key);
      if(queued.get(c.key)?.cause==='hover')queued.delete(c.key);
    }, {passive:true});
  }
  if (settings.focus) document.addEventListener('focusin', event => schedule(eventLink(event),'focus'));

  document.addEventListener('next-rust:navigation:after',()=>{
    for(const timer of hoverTimers.values())clearTimeout(timer);
    hoverTimers.clear();pending.clear();clearIntents();
    // Retain completed documents and the allowlist across compatible shell
    // navigations. The background revision timer invalidates both together.
  });
  if (settings.viewport && 'IntersectionObserver' in window) {
    const observer = new IntersectionObserver(entries => entries.forEach(entry => {
      if (entry.isIntersecting) { observer.unobserve(entry.target); schedule(entry.target,'viewport'); }
    }));
    const observe = root => {
      if (root?.matches?.(selector) && candidate(root)) observer.observe(root);
      root?.querySelectorAll?.(selector).forEach(link => {if(candidate(link))observer.observe(link);});
    };
    observe(document);
    document.body.addEventListener('htmx:load', event => observe(event.detail.elt));
    document.addEventListener('next-rust:navigation:after',()=>observe(document));
  }
})();
