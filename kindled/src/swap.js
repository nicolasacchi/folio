
(function(){
'use strict';
// Changes the page without a page load; swap.rs says why. The browser is a
// Chromium 75, so nothing newer than ES2017 is used.
var origin=location.origin,busy=false,timer=0,pressed=null;
var again=document.querySelector("meta[name='folio-again']");

function wait(){
  if(again)timer=setTimeout(function(){
    // Whoever has scrolled is reading: the page is not taken from under his eyes.
    if(window.scrollY>window.innerHeight/4){wait();return}
    go(new URL(again.getAttribute('data-to')||'',location.href).href,null,true);
  },1000*again.getAttribute('content'));
}

// The new page runs this script anew. The scroll position stays over the
// change: right for a page that looks again by itself, for no other.
function show(html,url,same){
  history.replaceState(null,'',url);
  document.open();document.write(html);document.close();
  if(same)return;
  var name=new URL(url).hash.slice(1),place=name&&document.getElementById(decodeURIComponent(name));
  if(place)place.scrollIntoView();else window.scrollTo(0,0);
}

// A real page load. To an address that differs from the page's own only in
// what follows the #, the browser would jump and load nothing, so the page
// takes another address before.
function load(url){
  if(url.indexOf('#')>0)history.replaceState(null,'','/');
  location.replace(url);
}

function go(url,body,same,second){
  if(busy&&!second)return;
  busy=true;clearTimeout(timer);
  var asked={headers:{'X-Folio-Swap':'1'},cache:'no-store'};
  if(body){asked.method='POST';asked.body=body}
  fetch(url,asked).then(function(answer){
    var to=answer.headers.get('X-Folio-To');
    if(to){
      to=new URL(to,url);busy=false;
      if(to.origin===origin)go(to.href,null,same);else location.href=to.href;
      return null;
    }
    if(answer.status===204){busy=false;wait();return null}
    if(!body&&answer.ok&&!answer.headers.get('X-Folio-Offline')){load(url);return null}
    return answer.text();
  }).then(function(html){
    if(html!==null)show(html,body?location.href:url,same);
  },function(){
    // The daemon starts again. What was sent once is never sent twice.
    if(body){busy=false;wait()}
    else if(second)load(url);
    else setTimeout(function(){go(url,null,same,true)},1500);
  });
}

document.addEventListener('click',function(e){
  var at=e.target.closest;
  if(!at||e.defaultPrevented)return;
  var button=e.target.closest('button,input[type=submit]');
  if(button)pressed=button;
  var a=e.target.closest('a[href]');
  if(!a||a.origin!==origin||a.getAttribute('href').charAt(0)==='#')return;
  e.preventDefault();go(a.href);
});

document.addEventListener('submit',function(e){
  var f=e.target,by=e.submitter||(pressed&&pressed.form===f?pressed:null);
  // By attribute: a field called action or method would hide the form's own.
  function said(name){return by&&by.getAttribute('form'+name)||f.getAttribute(name)||''}
  var url=new URL(said('action'),location.href),data=new URLSearchParams(new FormData(f));
  pressed=null;
  if(e.defaultPrevented||url.origin!==origin)return;
  if(by&&by.name)data.append(by.name,by.value);
  e.preventDefault();url.hash='';
  if(said('method').toLowerCase()==='post')go(url.href,data);
  else{url.search=data;go(url.href)}
});

// A page the browser brings back by itself is not in the middle of anything.
window.addEventListener('pageshow',function(){busy=false});
wait();
})();
