use std::fs;
use std::path::Path;
use std::time::Duration;

use ::adblock::resources::Resource;
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde_json::json;

use super::{NOOP_1S_MP4, TRANSPARENT_GIF_1X1};

pub const BRAVE_RESOURCES_JSON_URL: &str =
    "https://raw.githubusercontent.com/brave/adblock-resources/master/dist/resources.json";

const MAX_RESOURCES_JSON_BYTES: usize = 20 * 1024 * 1024;
const FORGIVING_BATCH_SIZE: usize = 64;
const MAX_PROCEDURAL_RULES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedirectPayload {
    pub content_type: String,
    pub body: Vec<u8>,
}

/// Результат условной загрузки `resources.json` (`ETag` / `If-Modified-Since`).
pub enum ResourcesFetchOutcome {
    NotModified,
    Updated {
        resources: Vec<Resource>,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

/// Готовый пакет защиты страницы: forgiving CSS + `##+js(...)` скриптлеты + процедурные фильтры.
#[derive(Debug, Clone, Default)]
pub struct PageShieldPlan {
    pub host: String,
    pub cosmetic_css: Option<String>,
    pub injected_script: Option<String>,
    pub procedural_actions: Vec<String>,
    pub hide_selector_count: usize,
}

impl PageShieldPlan {
    pub fn is_empty(&self) -> bool {
        self.cosmetic_css.is_none()
            && self.injected_script.is_none()
            && self.procedural_actions.is_empty()
    }
}

/// Встроенный набор `$redirect`-ресурсов и uBO/AdGuard скриптлетов.
/// Работает сразу оффлайн и дополняет `data/adblock/resources.json` недостающими скриптлетами
/// для видеоплееров (Kodik, CDNVideoHub, PlayerJS, CDA, AllVideo и всего веба).
pub fn builtin_fallback_resources() -> Vec<Resource> {
    let noop_js_b64 = B64.encode(b"(function(){})();\n");
    let noop_css_b64 = B64.encode(b"/* opvs noop */\n");
    let noop_txt_b64 = B64.encode(b"");
    let noop_html_b64 = B64.encode(b"<!DOCTYPE html><html><body></body></html>");
    let noop_vast_b64 = B64.encode(b"<VAST version=\"3.0\"/>");
    let gif_b64 = B64.encode(TRANSPARENT_GIF_1X1);
    let mp4_b64 = B64.encode(NOOP_1S_MP4);

    let list = json!([
        {
            "name": "noopjs",
            "aliases": ["noop.js", "noopjs.js", "empty"],
            "kind": { "mime": "application/javascript" },
            "content": noop_js_b64
        },
        {
            "name": "noopcss",
            "aliases": ["noop.css"],
            "kind": { "mime": "text/css" },
            "content": noop_css_b64
        },
        {
            "name": "nooptext",
            "aliases": ["noop.txt", "noop.json"],
            "kind": { "mime": "text/plain" },
            "content": noop_txt_b64
        },
        {
            "name": "noopframe",
            "aliases": ["noop.html"],
            "kind": { "mime": "text/html" },
            "content": noop_html_b64
        },
        {
            "name": "noopvast-3.0",
            "aliases": ["noopvast-2.0", "noopvast-4.0", "noopvmap-1.0"],
            "kind": { "mime": "application/xml" },
            "content": noop_vast_b64
        },
        {
            "name": "1x1.gif",
            "aliases": ["1x1-transparent.gif", "2x2.png", "3x2.png", "32x32.png"],
            "kind": { "mime": "image/gif" },
            "content": gif_b64
        },
        {
            "name": "noopmp4-1s",
            "aliases": ["noop-1s.mp4", "noopmp3-0.1s", "noop-0.1s.mp3"],
            "kind": { "mime": "video/mp4" },
            "content": mp4_b64
        },
        {
            "name": "set-constant.js",
            "aliases": [
                "set-constant",
                "set.js",
                "set",
                "trusted-set-constant",
                "ubo-set-constant.js",
                "ubo-set.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_SET_CONSTANT)
        },
        {
            "name": "abort-on-property-read.js",
            "aliases": [
                "abort-on-property-read",
                "aopr.js",
                "aopr",
                "ubo-abort-on-property-read.js",
                "ubo-aopr.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_AOPR)
        },
        {
            "name": "abort-on-property-write.js",
            "aliases": [
                "abort-on-property-write",
                "aopw.js",
                "aopw",
                "ubo-abort-on-property-write.js",
                "ubo-aopw.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_AOPW)
        },
        {
            "name": "abort-current-script.js",
            "aliases": [
                "abort-current-script",
                "acs.js",
                "acs",
                "ubo-abort-current-script.js",
                "ubo-acs.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_ACS)
        },
        {
            "name": "no-setTimeout-if.js",
            "aliases": [
                "no-setTimeout-if",
                "prevent-setTimeout",
                "nostif.js",
                "nostif",
                "setTimeout-defuser.js",
                "ubo-no-setTimeout-if.js",
                "ubo-nostif.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NOSTIF)
        },
        {
            "name": "no-setInterval-if.js",
            "aliases": [
                "no-setInterval-if",
                "prevent-setInterval",
                "nosiif.js",
                "nosiif",
                "setInterval-defuser.js",
                "ubo-no-setInterval-if.js",
                "ubo-nosiif.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NOSIIF)
        },
        {
            "name": "remove-attr.js",
            "aliases": [
                "remove-attr",
                "ra.js",
                "ra",
                "ubo-remove-attr.js",
                "ubo-ra.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_REMOVE_ATTR)
        },
        {
            "name": "remove-class.js",
            "aliases": [
                "remove-class",
                "rc.js",
                "rc",
                "ubo-remove-class.js",
                "ubo-rc.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_REMOVE_CLASS)
        },
        {
            "name": "no-window-open-if.js",
            "aliases": [
                "no-window-open-if",
                "prevent-window-open",
                "nowoif.js",
                "nowoif",
                "window.open-defuser.js",
                "ubo-no-window-open-if.js",
                "ubo-nowoif.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NOWOIF)
        },
        {
            "name": "no-fetch-if.js",
            "aliases": [
                "no-fetch-if",
                "prevent-fetch",
                "ubo-no-fetch-if.js",
                "ubo-prevent-fetch.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NO_FETCH_IF)
        },
        {
            "name": "no-xhr-if.js",
            "aliases": [
                "no-xhr-if",
                "prevent-xhr",
                "ubo-no-xhr-if.js",
                "ubo-prevent-xhr.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NO_XHR_IF)
        },
        {
            "name": "json-prune.js",
            "aliases": [
                "json-prune",
                "ubo-json-prune.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_JSON_PRUNE)
        },
        {
            "name": "json-prune-fetch-response.js",
            "aliases": [
                "json-prune-fetch-response",
                "ubo-json-prune-fetch-response.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_JSON_PRUNE_FETCH)
        },
        {
            "name": "json-prune-xhr-response.js",
            "aliases": [
                "json-prune-xhr-response",
                "ubo-json-prune-xhr-response.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_JSON_PRUNE_XHR)
        },
        {
            "name": "addEventListener-defuser.js",
            "aliases": [
                "addEventListener-defuser",
                "prevent-addEventListener",
                "aeld.js",
                "aeld",
                "ubo-addEventListener-defuser.js",
                "ubo-aeld.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_AELD)
        },
        {
            "name": "adjust-setTimeout.js",
            "aliases": [
                "adjust-setTimeout",
                "nano-stb.js",
                "nano-stb",
                "nano-setTimeout-booster.js",
                "nano-setTimeout-booster",
                "ubo-nano-stb.js",
                "ubo-adjust-setTimeout.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_ADJUST_SETTIMEOUT)
        },
        {
            "name": "adjust-setInterval.js",
            "aliases": [
                "adjust-setInterval",
                "nano-sib.js",
                "nano-sib",
                "nano-setInterval-booster.js",
                "nano-setInterval-booster",
                "ubo-nano-sib.js",
                "ubo-adjust-setInterval.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_ADJUST_SETINTERVAL)
        },
        {
            "name": "set-local-storage-item.js",
            "aliases": [
                "set-local-storage-item",
                "ubo-set-local-storage-item.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_SET_LOCAL_STORAGE)
        },
        {
            "name": "set-session-storage-item.js",
            "aliases": [
                "set-session-storage-item",
                "ubo-set-session-storage-item.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_SET_SESSION_STORAGE)
        },
        {
            "name": "noeval-if.js",
            "aliases": [
                "noeval-if",
                "prevent-eval-if",
                "noeval.js",
                "noeval",
                "ubo-noeval-if.js",
                "ubo-noeval.js"
            ],
            "kind": { "mime": "application/javascript" },
            "content": B64.encode(SCRIPTLET_NOEVAL_IF)
        }
    ]);

    let mut resources: Vec<Resource> = serde_json::from_value(list).unwrap_or_default();
    for res in &mut resources {
        if res.name.ends_with(".js") {
            let extra: Vec<String> = res
                .aliases
                .iter()
                .filter(|a| !a.ends_with(".js"))
                .map(|a| format!("{a}.js"))
                .collect();
            for a in extra {
                if a != res.name && !res.aliases.contains(&a) {
                    res.aliases.push(a);
                }
            }
        }
    }
    resources
}

const SCRIPTLET_SET_CONSTANT: &str = r##"(function(){
const chain='{{1}}';const cVal='{{2}}';
if(!chain||chain==='{{1}}')return;
let val;
if(cVal==='undefined')val=undefined;
else if(cVal==='false')val=false;
else if(cVal==='true')val=true;
else if(cVal==='null')val=null;
else if(cVal==='emptyArr')val=[];
else if(cVal==='emptyObj')val={};
else if(cVal==='noopFunc')val=function(){};
else if(cVal==='noopPromiseResolve')val=function(){return Promise.resolve();};
else if(cVal==='noopPromiseReject')val=function(){return Promise.reject();};
else if(cVal==='trueFunc')val=function(){return true;};
else if(cVal==='falseFunc')val=function(){return false;};
else if(cVal==="''")val='';
else if(/^-?\d+(\.\d+)?$/.test(cVal))val=Number(cVal);
else val=cVal;
const trap=function(owner,parts){
  const prop=parts[0];
  if(parts.length===1){
    try{Object.defineProperty(owner,prop,{configurable:true,get:function(){return val;},set:function(){}});}catch(_e){}
    return;
  }
  const rest=parts.slice(1);
  let cur=owner[prop];
  if(cur&&typeof cur==='object'){trap(cur,rest);return;}
  try{
    Object.defineProperty(owner,prop,{
      configurable:true,
      get:function(){return cur;},
      set:function(v){cur=v;if(v&&typeof v==='object')trap(v,rest);}
    });
  }catch(_e){}
};
trap(window,chain.split('.'));
})();"##;

const SCRIPTLET_AOPR: &str = r##"(function(){
const chain='{{1}}';
if(!chain||chain==='{{1}}')return;
const magic='opvs_abort_'+Math.random().toString(36).slice(2);
const abort=function(){throw new ReferenceError(magic);};
const trap=function(owner,parts){
  const prop=parts[0];
  if(parts.length===1){
    try{Object.defineProperty(owner,prop,{configurable:true,get:abort,set:function(){}});}catch(_e){}
    return;
  }
  const rest=parts.slice(1);
  let cur=owner[prop];
  if(cur&&typeof cur==='object'){trap(cur,rest);return;}
  try{
    Object.defineProperty(owner,prop,{
      configurable:true,
      get:function(){return cur;},
      set:function(v){cur=v;if(v&&typeof v==='object')trap(v,rest);}
    });
  }catch(_e){}
};
window.addEventListener('error',function(e){if(e&&e.message&&e.message.includes(magic)){e.stopImmediatePropagation();e.preventDefault();}},true);
trap(window,chain.split('.'));
})();"##;

const SCRIPTLET_AOPW: &str = r##"(function(){
const chain='{{1}}';
if(!chain||chain==='{{1}}')return;
const magic='opvs_abort_'+Math.random().toString(36).slice(2);
const abort=function(){throw new ReferenceError(magic);};
const trap=function(owner,parts){
  const prop=parts[0];
  if(parts.length===1){
    let cur=owner[prop];
    try{Object.defineProperty(owner,prop,{configurable:true,get:function(){return cur;},set:abort});}catch(_e){}
    return;
  }
  const rest=parts.slice(1);
  let cur=owner[prop];
  if(cur&&typeof cur==='object'){trap(cur,rest);return;}
  try{
    Object.defineProperty(owner,prop,{
      configurable:true,
      get:function(){return cur;},
      set:function(v){cur=v;if(v&&typeof v==='object')trap(v,rest);}
    });
  }catch(_e){}
};
window.addEventListener('error',function(e){if(e&&e.message&&e.message.includes(magic)){e.stopImmediatePropagation();e.preventDefault();}},true);
trap(window,chain.split('.'));
})();"##;

const SCRIPTLET_ACS: &str = r##"(function(){
const target='{{1}}';const needle='{{2}}';
if(!target||target==='{{1}}')return;
const re=(function(s){
  if(!s||s==='{{2}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const magic='opvs_acs_'+Math.random().toString(36).slice(2);
const check=function(){
  const sc=document.currentScript;
  if(!sc)return false;
  if(!re)return true;
  const txt=(sc.textContent||'')+' '+(sc.src||'');
  return re instanceof RegExp?re.test(txt):txt.includes(re);
};
window.addEventListener('error',function(e){if(e&&e.message&&e.message.includes(magic)){e.stopImmediatePropagation();e.preventDefault();}},true);
const parts=target.split('.');
let owner=window;
for(let i=0;i<parts.length-1;i++){
  if(!owner||typeof owner[parts[i]]!=='object')return;
  owner=owner[parts[i]];
}
const prop=parts[parts.length-1];
let cur=owner[prop];
try{
  Object.defineProperty(owner,prop,{
    configurable:true,
    get:function(){if(check())throw new ReferenceError(magic);return cur;},
    set:function(v){cur=v;}
  });
}catch(_e){}
})();"##;

const SCRIPTLET_NOSTIF: &str = r##"(function(){
const needle='{{1}}';const delayArg='{{2}}';
if(!needle||needle==='{{1}}')return;
const match=(function(s){
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const wantDelay=delayArg&&delayArg!=='{{2}}'?Number(delayArg):NaN;
const orig=window.setTimeout;
window.setTimeout=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const fnStr=typeof args[0]==='function'?String(args[0]):String(args[0]||'');
    const delay=Number(args[1])||0;
    const hit=match instanceof RegExp?match.test(fnStr):fnStr.includes(match);
    if(hit&&(isNaN(wantDelay)||delay===wantDelay))return 0;
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_NOSIIF: &str = r##"(function(){
const needle='{{1}}';const delayArg='{{2}}';
if(!needle||needle==='{{1}}')return;
const match=(function(s){
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const wantDelay=delayArg&&delayArg!=='{{2}}'?Number(delayArg):NaN;
const orig=window.setInterval;
window.setInterval=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const fnStr=typeof args[0]==='function'?String(args[0]):String(args[0]||'');
    const delay=Number(args[1])||0;
    const hit=match instanceof RegExp?match.test(fnStr):fnStr.includes(match);
    if(hit&&(isNaN(wantDelay)||delay===wantDelay))return 0;
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_REMOVE_ATTR: &str = r##"(function(){
const attrs='{{1}}';const sel='{{2}}';
if(!attrs||attrs==='{{1}}')return;
const list=attrs.split(/\s*\|\s*/).filter(Boolean);
const q=sel&&sel!=='{{2}}'?sel:list.map(function(a){return '['+a+']';}).join(',');
const run=function(){
  try{document.querySelectorAll(q).forEach(function(el){list.forEach(function(a){el.removeAttribute(a);});});}catch(_e){}
};
if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',run,{once:true});else run();
try{new MutationObserver(run).observe(document.documentElement||document,{childList:true,subtree:true,attributes:true});}catch(_e){}
})();"##;

const SCRIPTLET_REMOVE_CLASS: &str = r##"(function(){
const classes='{{1}}';const sel='{{2}}';
if(!classes||classes==='{{1}}')return;
const list=classes.split(/\s*\|\s*/).filter(Boolean);
const q=sel&&sel!=='{{2}}'?sel:list.map(function(c){return '.'+c;}).join(',');
const run=function(){
  try{document.querySelectorAll(q).forEach(function(el){list.forEach(function(c){el.classList.remove(c);});});}catch(_e){}
};
if(document.readyState==='loading')document.addEventListener('DOMContentLoaded',run,{once:true});else run();
try{new MutationObserver(run).observe(document.documentElement||document,{childList:true,subtree:true,attributes:true});}catch(_e){}
})();"##;

const SCRIPTLET_NOWOIF: &str = r##"(function(){
const needle='{{1}}';
const match=(function(s){
  if(!s||s==='{{1}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const orig=window.open;
window.open=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const url=String(args[0]||'');
    const hit=!match||(match instanceof RegExp?match.test(url):url.includes(match));
    if(hit)return null;
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_NO_FETCH_IF: &str = r##"(function(){
const raw='{{1}}';const respArg='{{2}}';
if(!raw||raw==='{{1}}')return;
const toMatcher=function(s){
  let neg=false;
  if(s.startsWith('!')){neg=true;s=s.slice(1);}
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return {neg:neg,re:new RegExp(s.slice(1,i),s.slice(i+1))};}catch(_e){}
  }
  return {neg:neg,str:s};
};
const testM=function(val,m){
  const ok=m.re?m.re.test(val):val.includes(m.str);
  return m.neg?!ok:ok;
};
const conds=[];
raw.split(/\s+/).filter(Boolean).forEach(function(tok){
  const idx=tok.indexOf(':');
  if(idx>0&&!tok.startsWith('/')&&!tok.startsWith('http')){
    conds.push({key:tok.slice(0,idx),m:toMatcher(tok.slice(idx+1))});
  }else{
    conds.push({key:'url',m:toMatcher(tok)});
  }
});
if(!conds.length)return;
let body='';let mime='text/plain; charset=utf-8';
if(respArg==='emptyObj'){body='{}';mime='application/json; charset=utf-8';}
else if(respArg==='emptyArr'){body='[]';mime='application/json; charset=utf-8';}
else if(respArg==='emptyStr'||!respArg||respArg==='{{2}}'){body='';}
const orig=window.fetch;
if(typeof orig!=='function')return;
window.fetch=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const inp=args[0];const init=args[1]||{};
    const url=typeof inp==='string'?inp:(inp&&typeof inp.url==='string'?inp.url:String(inp||''));
    const method=String(init.method||(inp&&inp.method)||'GET');
    let hit=true;
    for(let i=0;i<conds.length;i++){
      const c=conds[i];
      const v=c.key==='url'?url:(c.key==='method'?method:String(init[c.key]||''));
      if(!testM(v,c.m)){hit=false;break;}
    }
    if(hit){
      try{
        const r=new Response(body,{status:200,statusText:'OK',headers:{'Content-Type':mime}});
        Object.defineProperty(r,'url',{value:url});
        return Promise.resolve(r);
      }catch(_e){return Promise.resolve(new Response(''));}
    }
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_NO_XHR_IF: &str = r##"(function(){
const raw='{{1}}';const respArg='{{2}}';
if(!raw||raw==='{{1}}')return;
const toMatcher=function(s){
  let neg=false;
  if(s.startsWith('!')){neg=true;s=s.slice(1);}
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return {neg:neg,re:new RegExp(s.slice(1,i),s.slice(i+1))};}catch(_e){}
  }
  return {neg:neg,str:s};
};
const testM=function(val,m){
  const ok=m.re?m.re.test(val):val.includes(m.str);
  return m.neg?!ok:ok;
};
const conds=[];
raw.split(/\s+/).filter(Boolean).forEach(function(tok){
  const idx=tok.indexOf(':');
  if(idx>0&&!tok.startsWith('/')&&!tok.startsWith('http')){
    conds.push({key:tok.slice(0,idx),m:toMatcher(tok.slice(idx+1))});
  }else{
    conds.push({key:'url',m:toMatcher(tok)});
  }
});
if(!conds.length)return;
let body='';
if(respArg==='emptyObj')body='{}';
else if(respArg==='emptyArr')body='[]';
const proto=XMLHttpRequest.prototype;
const origOpen=proto.open;
const origSend=proto.send;
proto.open=new Proxy(origOpen,{
  apply:function(t,thisArg,args){
    const method=String(args[0]||'GET');
    const url=String(args[1]||'');
    let hit=true;
    for(let i=0;i<conds.length;i++){
      const c=conds[i];
      const v=c.key==='url'?url:(c.key==='method'?method:'');
      if(!testM(v,c.m)){hit=false;break;}
    }
    thisArg.__opvs_xhr_blk=hit?url:null;
    return Reflect.apply(t,thisArg,args);
  }
});
proto.send=new Proxy(origSend,{
  apply:function(t,thisArg,args){
    if(thisArg&&thisArg.__opvs_xhr_blk){
      const url=thisArg.__opvs_xhr_blk;
      let respVal=body;
      if(thisArg.responseType==='json'){try{respVal=JSON.parse(body||'{}');}catch(_e){respVal={};}}
      try{
        Object.defineProperty(thisArg,'readyState',{configurable:true,value:4});
        Object.defineProperty(thisArg,'status',{configurable:true,value:200});
        Object.defineProperty(thisArg,'statusText',{configurable:true,value:'OK'});
        Object.defineProperty(thisArg,'responseURL',{configurable:true,value:url});
        Object.defineProperty(thisArg,'response',{configurable:true,value:respVal});
        Object.defineProperty(thisArg,'responseText',{configurable:true,value:body});
      }catch(_e){}
      setTimeout(function(){
        try{
          thisArg.dispatchEvent(new Event('readystatechange'));
          thisArg.dispatchEvent(new ProgressEvent('load'));
          thisArg.dispatchEvent(new ProgressEvent('loadend'));
        }catch(_e){}
      },1);
      return;
    }
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_JSON_PRUNE: &str = r##"(function(){
const rawPrune='{{1}}';const rawReq='{{2}}';const rawStack='{{3}}';
if(!rawPrune||rawPrune==='{{1}}')return;
const prunePaths=rawPrune.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');});
const reqPaths=(rawReq&&rawReq!=='{{2}}')?rawReq.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');}):[];
const stackNeedle=(rawStack&&rawStack!=='{{3}}')?rawStack:'';
const hasPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return false;
  const k=parts[idx];
  if(idx===parts.length-1){
    if(k==='*'||k==='[]')return Object.keys(obj).length>0;
    return Object.prototype.hasOwnProperty.call(obj,k);
  }
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++){if(hasPath(vals[i],parts,idx+1))return true;}
    return false;
  }
  return hasPath(obj[k],parts,idx+1);
};
const delPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return;
  const k=parts[idx];
  if(idx===parts.length-1){
    if(k==='*'||k==='[]'){
      if(Array.isArray(obj))obj.length=0;
      else Object.keys(obj).forEach(function(x){delete obj[x];});
    }else if(Object.prototype.hasOwnProperty.call(obj,k)){
      delete obj[k];
    }
    return;
  }
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++)delPath(vals[i],parts,idx+1);
    return;
  }
  if(Object.prototype.hasOwnProperty.call(obj,k))delPath(obj[k],parts,idx+1);
};
const origParse=JSON.parse;
JSON.parse=new Proxy(origParse,{
  apply:function(t,thisArg,args){
    const res=Reflect.apply(t,thisArg,args);
    if(!res||typeof res!=='object')return res;
    if(stackNeedle){
      const st=String((new Error()).stack||'');
      if(!st.includes(stackNeedle))return res;
    }
    for(let i=0;i<reqPaths.length;i++){if(!hasPath(res,reqPaths[i],0))return res;}
    for(let i=0;i<prunePaths.length;i++)delPath(res,prunePaths[i],0);
    return res;
  }
});
})();"##;

const SCRIPTLET_JSON_PRUNE_FETCH: &str = r##"(function(){
const rawPrune='{{1}}';const rawReq='{{2}}';const rawMatch='{{3}}';const rawMatch4='{{4}}';
if(!rawPrune||rawPrune==='{{1}}')return;
const prunePaths=rawPrune.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');});
const reqPaths=(rawReq&&rawReq!=='{{2}}'&&rawReq!=='propsToMatch')?rawReq.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');}):[];
let matchSpec='';
if(rawReq==='propsToMatch'&&rawMatch&&rawMatch!=='{{3}}')matchSpec=rawMatch;
else if(rawMatch==='propsToMatch'&&rawMatch4&&rawMatch4!=='{{4}}')matchSpec=rawMatch4;
else if(rawMatch&&rawMatch!=='{{3}}'&&rawMatch!=='propsToMatch')matchSpec=rawMatch;
const urlMatcher=(function(s){
  if(!s)return null;
  const tok=s.replace(/^url:/,'').trim();
  if(tok.startsWith('/')&&tok.lastIndexOf('/')>0){
    const i=tok.lastIndexOf('/');
    try{return new RegExp(tok.slice(1,i),tok.slice(i+1));}catch(_e){}
  }
  return tok;
})(matchSpec);
const hasPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return false;
  const k=parts[idx];
  if(idx===parts.length-1)return k==='*'?Object.keys(obj).length>0:Object.prototype.hasOwnProperty.call(obj,k);
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++){if(hasPath(vals[i],parts,idx+1))return true;}
    return false;
  }
  return hasPath(obj[k],parts,idx+1);
};
const delPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return;
  const k=parts[idx];
  if(idx===parts.length-1){
    if(k==='*'||k==='[]'){if(Array.isArray(obj))obj.length=0;else Object.keys(obj).forEach(function(x){delete obj[x];});}
    else if(Object.prototype.hasOwnProperty.call(obj,k))delete obj[k];
    return;
  }
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++)delPath(vals[i],parts,idx+1);
    return;
  }
  if(Object.prototype.hasOwnProperty.call(obj,k))delPath(obj[k],parts,idx+1);
};
const pruneObj=function(obj){
  if(!obj||typeof obj!=='object')return obj;
  for(let i=0;i<reqPaths.length;i++){if(!hasPath(obj,reqPaths[i],0))return obj;}
  for(let i=0;i<prunePaths.length;i++)delPath(obj,prunePaths[i],0);
  return obj;
};
const orig=window.fetch;
if(typeof orig!=='function')return;
window.fetch=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const inp=args[0];
    const url=typeof inp==='string'?inp:(inp&&typeof inp.url==='string'?inp.url:'');
    const hit=!urlMatcher||(urlMatcher instanceof RegExp?urlMatcher.test(url):url.includes(urlMatcher));
    const p=Reflect.apply(t,thisArg,args);
    if(!hit)return p;
    return p.then(function(resp){
      const oJson=resp.json.bind(resp);
      const oText=resp.text.bind(resp);
      resp.json=function(){return oJson().then(pruneObj);};
      resp.text=function(){return oText().then(function(txt){try{return JSON.stringify(pruneObj(JSON.parse(txt)));}catch(_e){return txt;}});};
      return resp;
    });
  }
});
})();"##;

const SCRIPTLET_JSON_PRUNE_XHR: &str = r##"(function(){
const rawPrune='{{1}}';const rawReq='{{2}}';const rawMatch='{{3}}';const rawMatch4='{{4}}';
if(!rawPrune||rawPrune==='{{1}}')return;
const prunePaths=rawPrune.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');});
const reqPaths=(rawReq&&rawReq!=='{{2}}'&&rawReq!=='propsToMatch')?rawReq.split(/\s+/).filter(Boolean).map(function(p){return p.split('.');}):[];
let matchSpec='';
if(rawReq==='propsToMatch'&&rawMatch&&rawMatch!=='{{3}}')matchSpec=rawMatch;
else if(rawMatch==='propsToMatch'&&rawMatch4&&rawMatch4!=='{{4}}')matchSpec=rawMatch4;
else if(rawMatch&&rawMatch!=='{{3}}'&&rawMatch!=='propsToMatch')matchSpec=rawMatch;
const urlMatcher=(function(s){
  if(!s)return null;
  const tok=s.replace(/^url:/,'').trim();
  if(tok.startsWith('/')&&tok.lastIndexOf('/')>0){
    const i=tok.lastIndexOf('/');
    try{return new RegExp(tok.slice(1,i),tok.slice(i+1));}catch(_e){}
  }
  return tok;
})(matchSpec);
const hasPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return false;
  const k=parts[idx];
  if(idx===parts.length-1)return k==='*'?Object.keys(obj).length>0:Object.prototype.hasOwnProperty.call(obj,k);
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++){if(hasPath(vals[i],parts,idx+1))return true;}
    return false;
  }
  return hasPath(obj[k],parts,idx+1);
};
const delPath=function(obj,parts,idx){
  if(!obj||typeof obj!=='object')return;
  const k=parts[idx];
  if(idx===parts.length-1){
    if(k==='*'||k==='[]'){if(Array.isArray(obj))obj.length=0;else Object.keys(obj).forEach(function(x){delete obj[x];});}
    else if(Object.prototype.hasOwnProperty.call(obj,k))delete obj[k];
    return;
  }
  if(k==='*'||k==='[]'){
    const vals=Array.isArray(obj)?obj:Object.values(obj);
    for(let i=0;i<vals.length;i++)delPath(vals[i],parts,idx+1);
    return;
  }
  if(Object.prototype.hasOwnProperty.call(obj,k))delPath(obj[k],parts,idx+1);
};
const pruneObj=function(obj){
  if(!obj||typeof obj!=='object')return obj;
  for(let i=0;i<reqPaths.length;i++){if(!hasPath(obj,reqPaths[i],0))return obj;}
  for(let i=0;i<prunePaths.length;i++)delPath(obj,prunePaths[i],0);
  return obj;
};
const proto=XMLHttpRequest.prototype;
const origOpen=proto.open;
const respDesc=Object.getOwnPropertyDescriptor(proto,'response');
const textDesc=Object.getOwnPropertyDescriptor(proto,'responseText');
proto.open=new Proxy(origOpen,{
  apply:function(t,thisArg,args){
    const url=String(args[1]||'');
    thisArg.__opvs_jpx_hit=!urlMatcher||(urlMatcher instanceof RegExp?urlMatcher.test(url):url.includes(urlMatcher));
    return Reflect.apply(t,thisArg,args);
  }
});
if(textDesc&&textDesc.get){
  Object.defineProperty(proto,'responseText',{
    configurable:true,
    get:function(){
      const raw=textDesc.get.call(this);
      if(!this.__opvs_jpx_hit||typeof raw!=='string'||!raw)return raw;
      try{return JSON.stringify(pruneObj(JSON.parse(raw)));}catch(_e){return raw;}
    }
  });
}
if(respDesc&&respDesc.get){
  Object.defineProperty(proto,'response',{
    configurable:true,
    get:function(){
      const raw=respDesc.get.call(this);
      if(!this.__opvs_jpx_hit||!raw)return raw;
      if(typeof raw==='string'){try{return JSON.stringify(pruneObj(JSON.parse(raw)));}catch(_e){return raw;}}
      if(typeof raw==='object'){try{return pruneObj(raw);}catch(_e){return raw;}}
      return raw;
    }
  });
}
})();"##;

const SCRIPTLET_AELD: &str = r##"(function(){
const evArg='{{1}}';const fnArg='{{2}}';
const toM=function(s){
  if(!s||s==='{{1}}'||s==='{{2}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
};
const evM=toM(evArg);const fnM=toM(fnArg);
if(!evM&&!fnM)return;
const testM=function(v,m){if(!m)return true;return m instanceof RegExp?m.test(v):v.includes(m);};
const orig=EventTarget.prototype.addEventListener;
EventTarget.prototype.addEventListener=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const ev=String(args[0]||'');
    const fn=typeof args[1]==='function'?String(args[1]):(args[1]&&typeof args[1].handleEvent==='function'?String(args[1].handleEvent):'');
    if(testM(ev,evM)&&testM(fn,fnM))return;
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_ADJUST_SETTIMEOUT: &str = r##"(function(){
const needle='{{1}}';const delayArg='{{2}}';const boostArg='{{3}}';
const match=(function(s){
  if(!s||s==='{{1}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const wantDelay=(delayArg&&delayArg!=='{{2}}'&&delayArg!=='*')?Number(delayArg):NaN;
let boost=(boostArg&&boostArg!=='{{3}}')?Number(boostArg):0.05;
if(!isFinite(boost)||boost<=0)boost=0.05;
const orig=window.setTimeout;
window.setTimeout=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const fnStr=typeof args[0]==='function'?String(args[0]):String(args[0]||'');
    const delay=Number(args[1])||0;
    const hit=!match||(match instanceof RegExp?match.test(fnStr):fnStr.includes(match));
    if(hit&&(isNaN(wantDelay)||delay===wantDelay)){
      args[1]=Math.max(1,Math.round(delay*boost));
    }
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_ADJUST_SETINTERVAL: &str = r##"(function(){
const needle='{{1}}';const delayArg='{{2}}';const boostArg='{{3}}';
const match=(function(s){
  if(!s||s==='{{1}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const wantDelay=(delayArg&&delayArg!=='{{2}}'&&delayArg!=='*')?Number(delayArg):NaN;
let boost=(boostArg&&boostArg!=='{{3}}')?Number(boostArg):0.05;
if(!isFinite(boost)||boost<=0)boost=0.05;
const orig=window.setInterval;
window.setInterval=new Proxy(orig,{
  apply:function(t,thisArg,args){
    const fnStr=typeof args[0]==='function'?String(args[0]):String(args[0]||'');
    const delay=Number(args[1])||0;
    const hit=!match||(match instanceof RegExp?match.test(fnStr):fnStr.includes(match));
    if(hit&&(isNaN(wantDelay)||delay===wantDelay)){
      args[1]=Math.max(1,Math.round(delay*boost));
    }
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

const SCRIPTLET_SET_LOCAL_STORAGE: &str = r##"(function(){
const k='{{1}}';const v='{{2}}';
if(!k||k==='{{1}}')return;
try{
  if(v==='$remove$')window.localStorage.removeItem(k);
  else if(v!=='{{2}}')window.localStorage.setItem(k,v==="''"?'':v);
}catch(_e){}
})();"##;

const SCRIPTLET_SET_SESSION_STORAGE: &str = r##"(function(){
const k='{{1}}';const v='{{2}}';
if(!k||k==='{{1}}')return;
try{
  if(v==='$remove$')window.sessionStorage.removeItem(k);
  else if(v!=='{{2}}')window.sessionStorage.setItem(k,v==="''"?'':v);
}catch(_e){}
})();"##;

const SCRIPTLET_NOEVAL_IF: &str = r##"(function(){
const needle='{{1}}';
const match=(function(s){
  if(!s||s==='{{1}}')return null;
  if(s.startsWith('/')&&s.lastIndexOf('/')>0){
    const i=s.lastIndexOf('/');
    try{return new RegExp(s.slice(1,i),s.slice(i+1));}catch(_e){}
  }
  return s;
})(needle);
const origEval=window.eval;
window.eval=new Proxy(origEval,{
  apply:function(t,thisArg,args){
    const code=String(args[0]||'');
    const hit=!match||(match instanceof RegExp?match.test(code):code.includes(match));
    if(hit)return undefined;
    return Reflect.apply(t,thisArg,args);
  }
});
})();"##;

/// Загружает `data/adblock/resources.json` с диска либо откатывается на встроенный базовый набор.
/// Возвращает `(resources, from_disk)`.
pub fn load_resources_from_disk(data_dir: &Path) -> (Vec<Resource>, bool) {
    let path = data_dir.join("adblock").join("resources.json");
    if let Ok(raw) = fs::read_to_string(&path) {
        if !raw.is_empty() && raw.len() <= MAX_RESOURCES_JSON_BYTES {
            if let Ok(mut parsed) = serde_json::from_str::<Vec<Resource>>(&raw) {
                if !parsed.is_empty() {
                    merge_missing_builtins(&mut parsed);
                    return (parsed, true);
                }
            }
        }
    }
    (builtin_fallback_resources(), false)
}

fn merge_missing_builtins(target: &mut Vec<Resource>) {
    let mut existing: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in target.iter() {
        existing.insert(r.name.clone());
        for a in &r.aliases {
            existing.insert(a.clone());
        }
    }
    for mut fallback in builtin_fallback_resources() {
        if let Some(found) = target.iter_mut().find(|r| r.name == fallback.name) {
            for a in fallback.aliases {
                if existing.insert(a.clone()) {
                    found.aliases.push(a);
                }
            }
            continue;
        }
        fallback.aliases.retain(|a| !existing.contains(a));
        existing.insert(fallback.name.clone());
        for a in &fallback.aliases {
            existing.insert(a.clone());
        }
        target.push(fallback);
    }
}

/// Условно скачивает `brave/adblock-resources/dist/resources.json` с поддержкой `ETag` / `If-Modified-Since`
/// и атомарно сохраняет его в `data/adblock/resources.json` при обновлении.
pub async fn download_resources_json_conditional(
    client: &reqwest::Client,
    data_dir: &Path,
    etag: Option<&str>,
    last_modified: Option<&str>,
) -> Result<ResourcesFetchOutcome, String> {
    let mut req = client.get(BRAVE_RESOURCES_JSON_URL);
    if let Some(tag) = etag.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_NONE_MATCH, tag);
    }
    if let Some(lm) = last_modified.map(str::trim).filter(|s| !s.is_empty()) {
        req = req.header(reqwest::header::IF_MODIFIED_SINCE, lm);
    }

    let resp = req
        .send()
        .await
        .map_err(|e| format!("Ошибка загрузки resources.json: {e}"))?;

    if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ResourcesFetchOutcome::NotModified);
    }

    if !resp.status().is_success() {
        return Err(format!(
            "resources.json вернул статус HTTP {}",
            resp.status()
        ));
    }

    let next_etag = resp
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let next_last_modified = resp
        .headers()
        .get(reqwest::header::LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("Ошибка чтения resources.json: {e}"))?;

    if bytes.is_empty() || bytes.len() > MAX_RESOURCES_JSON_BYTES {
        return Err("Некорректный размер resources.json".to_string());
    }

    let mut parsed: Vec<Resource> = serde_json::from_slice(&bytes)
        .map_err(|e| format!("Ошибка парсинга resources.json: {e}"))?;
    if parsed.is_empty() {
        return Err("resources.json не содержит ресурсов".to_string());
    }

    let adblock_dir = data_dir.join("adblock");
    let _ = fs::create_dir_all(&adblock_dir);
    let cache_path = adblock_dir.join("resources.json");
    let tmp_path = cache_path.with_extension("json.tmp");
    if fs::write(&tmp_path, &bytes).is_ok() && fs::rename(&tmp_path, &cache_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::write(&cache_path, &bytes);
    }

    merge_missing_builtins(&mut parsed);
    Ok(ResourcesFetchOutcome::Updated {
        resources: parsed,
        etag: next_etag,
        last_modified: next_last_modified,
    })
}

/// Скачивает официальный `brave/adblock-resources/dist/resources.json` (скриптлеты uBO + редиректы)
/// и атомарно сохраняет его в `data/adblock/resources.json`.
pub async fn download_resources_json(
    client: &reqwest::Client,
    data_dir: &Path,
) -> Result<Vec<Resource>, String> {
    match download_resources_json_conditional(client, data_dir, None, None).await? {
        ResourcesFetchOutcome::Updated { resources, .. } => Ok(resources),
        ResourcesFetchOutcome::NotModified => Ok(load_resources_from_disk(data_dir).0),
    }
}

/// Синхронная загрузка `resources.json` из фонового потока (если файла ещё нет на диске).
pub fn download_resources_json_blocking(
    data_dir: &Path,
    user_agent: &str,
) -> Result<Vec<Resource>, String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Ошибка runtime для resources.json: {e}"))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent(user_agent)
            .build()
            .map_err(|e| format!("Ошибка HTTP-клиента resources.json: {e}"))?;
        download_resources_json(&client, data_dir).await
    })
}

/// Декодирует data-URI из `BlockerResult.redirect` (`data:application/javascript;base64,...`)
/// в готовый бинарный ответ с Content-Type для `WebResourceRequested`.
pub fn parse_redirect_data_uri(uri: &str) -> Option<RedirectPayload> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    let is_b64 = meta.ends_with(";base64") || meta.eq_ignore_ascii_case("base64");
    let mime_raw = if let Some(m) = meta.strip_suffix(";base64") {
        m.trim()
    } else if meta.eq_ignore_ascii_case("base64") {
        ""
    } else {
        meta.trim()
    };
    let content_type = if mime_raw.is_empty() {
        "text/plain; charset=utf-8".to_string()
    } else {
        mime_raw.to_string()
    };

    let body = if is_b64 {
        B64.decode(payload.trim()).ok()?
    } else {
        percent_decode_bytes(payload)
    };

    Some(RedirectPayload { content_type, body })
}

fn percent_decode_bytes(s: &str) -> Vec<u8> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Собирает **неубиваемый косметический CSS** через CSS Selectors 4 `:is(...)` (forgiving selector list).
/// В отличие от `s1, s2, ..., sN { ... }`, один кривой или устаревший селектор внутри `:is(...)`
/// тихо пропускается Chromium и НЕ аннулирует все остальные правила.
/// Псевдоэлементы (`::before`, `::after`) выносятся отдельными правилами, т.к. `:is()` их не принимает.
pub fn build_forgiving_cosmetic_css(selectors: &[&str]) -> Option<String> {
    if selectors.is_empty() {
        return None;
    }

    let mut normal: Vec<&str> = Vec::with_capacity(selectors.len());
    let mut pseudo_elems: Vec<&str> = Vec::new();

    for &sel in selectors {
        let s = sel.trim();
        if s.is_empty() || s.contains('{') || s.contains('}') {
            continue;
        }
        if s.contains("::") {
            pseudo_elems.push(s);
        } else {
            normal.push(s);
        }
    }

    if normal.is_empty() && pseudo_elems.is_empty() {
        return None;
    }

    let mut rules =
        Vec::with_capacity(normal.len() / FORGIVING_BATCH_SIZE + pseudo_elems.len() + 1);
    for chunk in normal.chunks(FORGIVING_BATCH_SIZE) {
        rules.push(format!(
            ":is({}){{display:none!important;}}",
            chunk.join(",")
        ));
    }
    for pe in pseudo_elems {
        rules.push(format!("{pe}{{display:none!important;}}"));
    }
    Some(rules.join("\n"))
}

/// Собирает ранний JS-пакет для `AddScriptToExecuteOnDocumentCreated` (выполняется на `document_start`):
/// 1. Проверка хоста (не задевает кросс-доменные iframe и сторонние редиректы).
/// 2. Инъекция `##+js(...)` скриптлетов из `adblock-rust` до запуска скриптов страницы.
/// 3. Мгновенная установка `<style id="__opvs_cosmetic">` с forgiving `:is(...)` CSS.
/// 4. Движок процедурных фильтров (`:has-text`, `:upward`, `:has`, `:not`, `:matches-path`, `:style`, `:remove`).
pub fn build_document_start_script(plan: &PageShieldPlan) -> Option<String> {
    if plan.is_empty() || plan.host.is_empty() {
        return None;
    }

    let host_json = serde_json::to_string(&plan.host).ok()?;
    let css_json = match plan.cosmetic_css.as_deref() {
        Some(css) => serde_json::to_string(css).ok()?,
        None => "null".to_string(),
    };
    let proc_slice: Vec<&str> = plan
        .procedural_actions
        .iter()
        .take(MAX_PROCEDURAL_RULES)
        .map(String::as_str)
        .collect();
    let proc_json = serde_json::to_string(&proc_slice).ok()?;
    let scriptlets_block = plan.injected_script.as_deref().unwrap_or("");

    let mut out =
        String::with_capacity(scriptlets_block.len() + css_json.len() + proc_json.len() + 3072);

    out.push_str("(function(){\n");
    out.push_str(&format!(
        "const TARGET_HOST={host_json};\n\
         const curHost=(location.hostname||'').toLowerCase().replace(/^www\\./,'');\n\
         if(!curHost||(curHost!==TARGET_HOST&&!curHost.endsWith('.'+TARGET_HOST)))return;\n"
    ));

    if !scriptlets_block.trim().is_empty() {
        out.push_str(
            "if(!window.__opvs_shield_js_ran){\nwindow.__opvs_shield_js_ran=true;\ntry{\n",
        );
        out.push_str(scriptlets_block);
        out.push_str("\n}catch(_e){}\n}\n");
    }

    out.push_str(&build_cosmetic_and_procedural_body(&css_json, &proc_json));
    out.push_str("})();\n");
    Some(out)
}

/// Облегчённый JS-вызов для `ExecuteScript` при SPA-навигации (обновляет косметику и процедурные фильтры,
/// не перезапуская `##+js(...)` скриптлеты на уже живущем документе).
pub fn build_spa_cosmetic_update_script(plan: &PageShieldPlan) -> Option<String> {
    if plan.cosmetic_css.is_none() && plan.procedural_actions.is_empty() {
        return None;
    }
    let css_json = match plan.cosmetic_css.as_deref() {
        Some(css) => serde_json::to_string(css).ok()?,
        None => "null".to_string(),
    };
    let proc_slice: Vec<&str> = plan
        .procedural_actions
        .iter()
        .take(MAX_PROCEDURAL_RULES)
        .map(String::as_str)
        .collect();
    let proc_json = serde_json::to_string(&proc_slice).ok()?;

    Some(format!(
        "(function(){{\n{}\n}})();",
        build_cosmetic_and_procedural_body(&css_json, &proc_json)
    ))
}

fn build_cosmetic_and_procedural_body(css_json: &str, proc_json: &str) -> String {
    format!(
        r#"const CSS_TEXT={css_json};
const PROC_RAW={proc_json};
const applyCss=function(){{
  if(!CSS_TEXT)return;
  const root=document.head||document.documentElement;
  if(!root)return;
  let st=document.getElementById('__opvs_cosmetic');
  if(!st){{st=document.createElement('style');st.id='__opvs_cosmetic';root.appendChild(st);}}
  if(st.textContent!==CSS_TEXT)st.textContent=CSS_TEXT;
}};
applyCss();
if(!document.head){{document.addEventListener('DOMContentLoaded',applyCss,{{once:true}});}}
if(Array.isArray(PROC_RAW)&&PROC_RAW.length>0){{
  const parseMatcher=function(arg){{
    if(typeof arg!=='string')return null;
    if(arg.length>=2&&arg[0]==='/'){{
      const last=arg.lastIndexOf('/');
      if(last>0){{
        try{{return new RegExp(arg.slice(1,last),arg.slice(last+1));}}catch(_e){{}}
      }}
    }}
    return arg;
  }};
  const matchStr=function(text,m){{
    if(m instanceof RegExp)return m.test(text);
    return typeof m==='string'&&text.includes(m);
  }};
  const rules=[];
  for(let i=0;i<PROC_RAW.length;i++){{
    try{{
      const r=JSON.parse(PROC_RAW[i]);
      if(r&&Array.isArray(r.selector)&&r.selector.length>0)rules.push(r);
    }}catch(_e){{}}
  }}
  window.__opvs_proc_rules=rules;
  const runProc=function(){{
    const active=window.__opvs_proc_rules;
    if(!Array.isArray(active)||!active.length||!document.documentElement)return;
    const curPath=(location.pathname||'')+(location.search||'');
    for(let rIdx=0;rIdx<active.length;rIdx++){{
      const rule=active[rIdx];
      let nodes=null;
      let aborted=false;
      for(let sIdx=0;sIdx<rule.selector.length;sIdx++){{
        const op=rule.selector[sIdx];
        if(!op||!op.type){{aborted=true;break;}}
        const t=op.type;
        const a=op.arg;
        if(t==='matches-path'){{
          const m=parseMatcher(a);
          if(!m||!matchStr(curPath,m)){{aborted=true;break;}}
          continue;
        }}
        if(t==='css-selector'){{
          try{{
            if(nodes===null){{
              nodes=Array.from(document.querySelectorAll(a));
            }}else{{
              const next=[];
              for(let k=0;k<nodes.length;k++){{
                nodes[k].querySelectorAll(a).forEach(function(c){{next.push(c);}});
              }}
              nodes=next;
            }}
          }}catch(_e){{aborted=true;break;}}
        }}else if(t==='has-text'){{
          if(nodes===null)nodes=Array.from(document.querySelectorAll('*'));
          const m=parseMatcher(a);
          nodes=m?nodes.filter(function(el){{return matchStr(el.textContent||'',m);}}):[];
        }}else if(t==='has'){{
          if(nodes===null)continue;
          nodes=nodes.filter(function(el){{try{{return Boolean(el.querySelector(a));}}catch(_e){{return false;}}}});
        }}else if(t==='not'){{
          if(nodes===null)continue;
          nodes=nodes.filter(function(el){{try{{return !el.matches(a);}}catch(_e){{return true;}}}});
        }}else if(t==='upward'){{
          if(nodes===null)continue;
          const depth=Number(a);
          const next=[];
          const seen=new Set();
          for(let k=0;k<nodes.length;k++){{
            let cur=nodes[k];
            if(Number.isInteger(depth)&&depth>0){{
              for(let d=0;d<depth&&cur;d++)cur=cur.parentElement;
            }}else if(typeof a==='string'&&a){{
              try{{cur=cur.parentElement?cur.parentElement.closest(a):null;}}catch(_e){{cur=null;}}
            }}
            if(cur&&!seen.has(cur)){{seen.add(cur);next.push(cur);}}
          }}
          nodes=next;
        }}else if(t==='min-text-length'){{
          if(nodes===null)continue;
          const minLen=Number(a)||0;
          nodes=nodes.filter(function(el){{return (el.textContent||'').length>=minLen;}});
        }}else if(t==='xpath'){{
          try{{
            const base=nodes===null?[document]:nodes;
            const next=[];
            for(let k=0;k<base.length;k++){{
              const xr=document.evaluate(a,base[k],null,XPathResult.ORDERED_NODE_SNAPSHOT_TYPE,null);
              for(let j=0;j<xr.snapshotLength;j++){{
                const item=xr.snapshotItem(j);
                if(item&&item.nodeType===1)next.push(item);
              }}
            }}
            nodes=next;
          }}catch(_e){{aborted=true;break;}}
        }}else{{
          aborted=true;break;
        }}
        if(nodes!==null&&nodes.length===0)break;
      }}
      if(aborted||!nodes||nodes.length===0)continue;
      const act=rule.action;
      for(let n=0;n<nodes.length;n++){{
        const el=nodes[n];
        if(!el||el.nodeType!==1)continue;
        try{{
          if(!act){{
            el.style.setProperty('display','none','important');
          }}else if(act.type==='remove'){{
            el.remove();
          }}else if(act.type==='style'&&typeof act.arg==='string'){{
            el.style.cssText+=(el.style.cssText?';':'')+act.arg;
          }}else if(act.type==='remove-attr'&&typeof act.arg==='string'){{
            el.removeAttribute(act.arg);
          }}else if(act.type==='remove-class'&&typeof act.arg==='string'){{
            el.classList.remove(act.arg);
          }}
        }}catch(_e){{}}
      }}
    }}
  }};
  if(!window.__opvs_proc_runner_installed){{
    window.__opvs_proc_runner_installed=true;
    let procTimer=null;
    const sched=function(){{
      if(procTimer)return;
      procTimer=setTimeout(function(){{procTimer=null;applyCss();runProc();}},250);
    }};
    if(document.readyState==='loading'){{
      document.addEventListener('DOMContentLoaded',function(){{applyCss();runProc();}},{{once:true}});
    }}else{{
      runProc();
    }}
    try{{
      new MutationObserver(sched).observe(document.documentElement||document,{{childList:true,subtree:true}});
    }}catch(_e){{}}
    window.addEventListener('yt-navigate-finish',sched);
    window.addEventListener('popstate',sched);
  }}else{{
    runProc();
  }}
}}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_fallback_resources_deserialize_cleanly_for_adblock_engine() {
        let resources = builtin_fallback_resources();
        assert!(resources.len() >= 27);
        assert!(resources.iter().any(|r| r.name == "noopjs"));
        assert!(resources.iter().any(|r| r.name == "noopmp4-1s"));
        assert!(resources
            .iter()
            .any(|r| r.aliases.iter().any(|a| a == "prevent-fetch")));
        assert!(resources
            .iter()
            .any(|r| r.aliases.iter().any(|a| a == "prevent-xhr")));
        assert!(resources
            .iter()
            .any(|r| r.aliases.iter().any(|a| a == "json-prune")));
        assert!(resources
            .iter()
            .any(|r| r.aliases.iter().any(|a| a == "prevent-addEventListener")));
    }

    #[test]
    fn parse_redirect_data_uri_decodes_base64_and_plain_payloads() {
        let js_uri = format!("data:application/javascript;base64,{}", B64.encode(b"1+1"));
        let decoded = parse_redirect_data_uri(&js_uri).expect("должен декодировать base64");
        assert_eq!(decoded.content_type, "application/javascript");
        assert_eq!(decoded.body, b"1+1");

        let txt_uri = "data:text/plain;charset=utf-8,hello%20world";
        let decoded_txt = parse_redirect_data_uri(txt_uri).expect("должен декодировать percent");
        assert_eq!(decoded_txt.content_type, "text/plain;charset=utf-8");
        assert_eq!(decoded_txt.body, b"hello world");
    }

    #[test]
    fn forgiving_css_isolates_batches_and_pseudo_elements() {
        let selectors = vec![
            ".ad-box",
            "ytd-rich-item-renderer:has(ytd-ad-slot-renderer)",
            ".broken::after",
            "bad{inject}",
        ];
        let css = build_forgiving_cosmetic_css(&selectors).expect("должен собрать CSS");
        assert!(css.contains(":is(.ad-box,ytd-rich-item-renderer:has(ytd-ad-slot-renderer)){display:none!important;}"));
        assert!(css.contains(".broken::after{display:none!important;}"));
        assert!(!css.contains("bad{inject}"));
    }

    #[test]
    fn document_start_script_includes_host_guard_scriptlets_and_procedural_runner() {
        let plan = PageShieldPlan {
            host: "youtube.com".into(),
            cosmetic_css: Some(":is(.ad){display:none!important;}".into()),
            injected_script: Some("window.__test_scriptlet = 1;".into()),
            procedural_actions: vec![
                r#"{"selector":[{"type":"css-selector","arg":"div"},{"type":"has-text","arg":"Ad"}],"action":null}"#.into(),
            ],
            hide_selector_count: 1,
        };
        let js = build_document_start_script(&plan).expect("должен собрать скрипт");
        assert!(js.contains("TARGET_HOST=\"youtube.com\""));
        assert!(js.contains("window.__test_scriptlet = 1;"));
        assert!(js.contains("__opvs_cosmetic"));
        assert!(js.contains("__opvs_proc_runner_installed"));
    }
}
