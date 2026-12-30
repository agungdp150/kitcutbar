// Runs the real panel script against a tiny DOM stub.
const fs=require('fs'),vm=require('vm'),assert=require('assert');
const src=fs.readFileSync(process.argv[2],'utf8').match(/<script>([\s\S]*)<\/script>/)[1];
const mk=()=>({dataset:{},style:{setProperty(){}},_c:new Set(),innerHTML:'',textContent:'',scrollTop:0,h:{},
  classList:{add(x){this.s.add(x)},remove(x){this.s.delete(x)},contains(x){return this.s.has(x)},toggle(){},s:new Set()},
  addEventListener(k,f){const o=this.h[k];this.h[k]=o?async e=>{await o(e);await f(e)}:f},querySelector(){return null},querySelectorAll(){return []},appendChild(){}});
const els={'#panel':mk(),'#modal-root':mk(),'#toast':mk()}; const btn={};
els['#modal-root'].querySelector=q=>btn[q]??=mk(); els['#modal-root'].querySelectorAll=q=>[btn[q]??=Object.assign(mk(),{dataset:{msend:'approve'}})];
let onUpd,onReview,calls=[],replies={};
const base={agent:'claude',model:'m',project:'p<b>',path:'/p',task:'t',todos:[],step:'s',elapsed:1,log:[],terminal:null,pending_cmd:null,approvals:[]};
const hook=n=>({...base,id:'claude:1',status:'waiting',approvals:n.map(i=>({id:i,tool:'Bash',detail:'rm <x> '+i,truncated:i==='long'}))});
let sessions=[hook(['a','b'])];
const settings={approvals:true,shortcuts:true,rules:true,agents:{},poll:2};
const ctx={console,setTimeout,clearTimeout,navigator:{},localStorage:{getItem(){},setItem(){}},
 document:{querySelector:q=>els[q],body:mk(),createElement:mk,addEventListener(k,f){(docH[k]??=[]).push(f)}},
 setInterval(){}};const docH={};const winH={};ctx.window={addEventListener(k,f){winH[k]=f},__TAURI__:{core:{invoke:async(c,a)=>{calls.push([c,a]);if(c in replies){const r=replies[c];if(r instanceof Error)throw r.message;return r}
  return {get_settings:settings,get_sessions:sessions,get_history:[],hook_status:{installed:true,files:[]},qwen_hook_status:{installed:false,files:[]},get_rules:[],get_usage:[],answer_approval:'ok',respond_approval:'ok'}[c]}},event:{listen:async(n,f)=>{if(n==='state://updated')onUpd=f;if(n==='panel://review')onReview=f}}}};
vm.createContext(ctx);vm.runInContext(src,ctx);
let mbRes;replies.menubar_state=new Promise(r=>mbRes=r);
const tick=()=>new Promise(r=>setTimeout(r,5)); const P=()=>els['#panel'].innerHTML, open=()=>els['#modal-root'].classList.contains('open'), T=()=>els['#toast'].textContent;
const click=async d=>{const el={dataset:d};await els['#panel'].h.click({target:{classList:{contains:()=>false},closest:q=>q==='[data-action]'?el:null},stopPropagation(){}});await tick()};
const upd=async s=>{await onUpd({payload:{sessions:s,history_count:0}});await tick()};
(async()=>{await tick();
 assert(calls.some(c=>c[0]==='menubar_state')&&P().includes('data-card')&&!/Menu bar <span/.test(P()),'menubar count hidden until known');
 mbRes({trusted:true,enabled:true,revealed:false,items:[{id:'m1',name:'M',icon:null,hidden:true},{id:'m2',name:'N',icon:null,hidden:false}]});await tick();
 assert(/Menu bar <span class="count">1<\/span>/.test(P()),'count appears without opening the tab');
 assert(P().includes('rm &lt;x&gt; a')&&P().includes('+1 more')&&!P().includes('<x>')&&!P().includes('p<b>'),'escaped card');
 await click({action:'approval',id:'claude:1',req:'a',intent:'approve'}); assert(open()&&els['#modal-root'].innerHTML.includes('rm &lt;x&gt; a'));
 await upd([hook(['b'])]); assert(!open()&&!els['#panel'].inert&&/Already/.test(T()),'closes when answered elsewhere');
 await click({action:'approval',id:'claude:1',req:'b',intent:'approve'});
 await btn['[data-mapprove]'].onclick({currentTarget:mk()});await tick();
 assert.deepEqual({...calls.filter(c=>c[0]==='answer_approval').pop()[1]},{id:'b',approve:true});
 assert(!open()&&T()==='ok'&&!P().includes('data-req')&&P().includes('Working'),'buttons vanish on press');
 replies.answer_approval=new Error('gone');await upd([hook(['c'])]);assert(P().includes('data-req="c"'));
 await click({action:'approval',id:'claude:1',req:'c',intent:'deny'});assert(!P().includes('data-req')&&T()==='gone');
 await upd([hook(['long'])]);assert(/data-intent="approve" disabled/.test(P()));
 const q={...base,id:'qwen:1',agent:'qwen',status:'waiting',pending_cmd:'Run ls?',terminal:{window_id:'1',tab_index:1,tty:'t'}};
 await upd([{...q,terminal:null}]);assert(!P().includes('data-action="approval"'),'uncertain tab: no buttons');
 replies.get_approval={agent:'qwen',project:'p',prompt:'Running S=',terminal:null,supported:false};
 await upd([q]);assert(P().includes('data-action="approval"'));
 await click({action:'approval',id:'qwen:1',intent:'approve'});assert(!open()&&!P().includes('data-action="approval"')&&/no longer/.test(T()),'the reported bug');
 replies.get_approval={agent:'qwen',project:'p',prompt:'Run ls?',terminal:{window_id:'1',tab_index:1,tty:'t'},supported:true};
 q.terminal={window_id:'1',tab_index:1,tty:'t'};await upd([{...q}]);await click({action:'approval',id:'qwen:1',intent:'approve'});assert(open());
 await upd([{...q,status:'working',pending_cmd:null,terminal:null}]);assert(!open(),'terminal modal closes');
 await upd([{...q}]);await click({action:'approval',id:'qwen:1',intent:'approve'});
 await btn['[data-msend]'].onclick();await tick();assert(!open()&&!P().includes('data-action="approval"'));
 assert.equal(calls.filter(c=>c[0]==='respond_approval').pop()[1].prompt,'Run ls?');assert.equal(calls.filter(c=>c[0]==='respond_approval').pop()[1].tty,'t');assert.equal(els['#panel'].inert,false);
 settings.approvals=false;await upd([hook(['z'])]);assert(!P().includes('data-req'),'switch off hides buttons');
 const one=async o=>{await upd([{...base,id:'claude:9',...o}]);return P()};
 let h=await one({status:'idle',elapsed:94});assert(!h.includes('class="bar"')&&/ran \d+m/.test(h),'idle: no bar');
 h=await one({status:'working'});assert(h.includes('indet'));
 h=await one({status:'waiting'});assert(!h.includes('class="bar"')&&h.includes('answer in the terminal'));
 h=await one({status:'idle',todos:[{label:'a',done:true},{label:'b',done:false}]});assert(!h.includes('class="bar"')&&h.includes('idle-row'),'idle row: one line, no bar');
 for(const st of ['idle','working']){await one({status:st});await click({action:'open-session',id:'claude:9'});assert.equal(P().includes('indet'),st==='working','detail '+st);await click({action:'back'});}
 await one({status:'idle',todos:[{label:'a',done:true},{label:'b',done:false}]});await click({action:'open-session',id:'claude:9'});
 assert(P().includes('width:50%'),'idle detail keeps the bar');await click({action:'back'});
 // idle rows: escaping, grouping, live elapsed, Enter opens detail
 h=await one({status:'idle',elapsed:300,project:'shop<b>',task:'Fix <cart>',jump:true});
 assert(h.includes('Idle (1)')&&h.includes('shop&lt;b&gt;')&&h.includes('Fix &lt;cart&gt;')&&!h.includes('<cart>')&&h.includes('ran 5m')&&h.includes('aria-label="Go to terminal"'),'idle row escaped');
 const idleS=[{...base,id:'codex:2',agent:'codex',status:'working',task:'w'},{...base,id:'claude:9',status:'idle',elapsed:300}];
 await upd(idleS);
 assert(P().indexOf('data-card="codex:2"')<P().indexOf('Idle (1)')&&P().indexOf('Idle (1)')<P().indexOf('data-card="claude:9"'),'idle group last');
 const iw={textContent:''};
 els['#panel'].querySelector=q=>q==='[data-card="claude:9"]'?{querySelector:s=>s==='[data-idle-when]'?iw:null}:null;
 await upd([{...idleS[0]},{...idleS[1],elapsed:125}]);
 assert.equal(iw.textContent,'ran 2m','idle elapsed ticks');
 els['#panel'].querySelector=()=>null;
 await els['#panel'].h.keydown({key:'Enter',metaKey:false,target:{classList:{contains:()=>false},closest:q=>q.includes('open-session')?{dataset:{action:'open-session',id:'claude:9'}}:null},preventDefault(){}});
 assert(P().includes('All agents'),'idle row opens detail on Enter');await click({action:'back'});
 let st={trusted:false,enabled:false,revealed:false,items:[]}; replies.menubar_state=st; const last=()=>calls[calls.length-1];
 await click({action:'tab',tab:'menubar'});assert(P().includes('Allow access'));
 Object.assign(st,{trusted:true});await click({action:'mb-recheck'});assert(P().includes('Turn on'));
 const it=(id,hidden)=>({id,name:'A<i>'+id,icon:null,hidden});
 replies.menubar_enable={...st,enabled:true,items:[it('x#0',false),it('y#0',true)]};
 await click({action:'mb-enable',on:'1'});assert(P().includes('Hidden (1)')&&P().includes('Always visible (1)')&&!P().includes('A<i>'));
 let done;replies.menubar_move=new Promise(r=>done=r);
 const c1=click({action:'mb-move',id:'x#0',hide:'1'});await tick();
 assert(P().includes('Moving…')&&/data-id="x#0"[^>]*disabled/.test(P()));
 const n0=calls.length;await click({action:'mb-move',id:'y#0',hide:'0'});assert.equal(calls.length,n0,'second click ignored');
 await upd([{...base,id:'claude:1',status:'working'}]);await click({action:'tab',tab:'menubar'});
 done({...st,enabled:true,items:[it('x#0',true),it('y#0',true)]});await c1;await tick();assert(P().includes('Hidden (2)')&&!P().includes('disabled'));
 replies.menubar_state={...st,enabled:true,items:[it('x#0',true)]};replies.menubar_move=new Error('too full');
 await click({action:'mb-move',id:'x#0',hide:'0'});assert(T()==='too full'&&P().includes('Hidden (1)')&&!P().includes('disabled'));
 replies.menubar_state={...st,enabled:true,items:[it('x#0',true),it('new#0',false)]};
 await click({action:'tab',tab:'active'});await click({action:'tab',tab:'menubar'});assert(P().includes('new#0'),'list refreshes on open');

 // new features
 settings.approvals=true;
 const U=[{agent:'codex',connected:true,windows:[{label:'5 hours',used_percent:25,resets_at:0},{label:'Week',used_percent:40,resets_at:0}],tokens_today:null,note:''},{agent:'claude',connected:false,windows:[],tokens_today:null,note:'Not connected.'},{agent:'qwen',connected:true,windows:[],tokens_today:84972846,note:'No <limits>'}];
 replies.get_usage=U;await winH.focus();await tick();await click({action:'tab',tab:'active'});
 assert(P().includes('60% left')&&P().includes('85.0M tokens')&&P().includes('Codex 60%')&&!P().includes('Not connected'));
 await click({action:'usage-toggle'});assert(P().includes('75% left')&&P().includes('data-action="usage-connect" data-on="1"')&&P().includes('No &lt;limits&gt;'),'connect is reachable');
 U[0].accounts=[{name:'home',plan:'plus',active:false,windows:[{label:'Week',used_percent:12,resets_at:0}]},{name:'spare',plan:'',active:false,windows:[]},
  {name:'work',plan:'team',active:true,windows:U[0].windows},{name:'',plan:'free',active:false,windows:[]}];
 await click({action:'usage-toggle'});await click({action:'usage-toggle'});
 assert(P().includes('<b>home</b><span>Plus</span>')&&P().includes('88% left')&&P().includes('<b>work</b><span>Team · in use</span>')&&P().includes('<b>spare</b></div><div class="usage-note">No limits recorded lately.')&&P().includes('<b>Free</b></div>'),'one block per account');
 U[0].accounts[1].windows=[{label:'Limit reached',used_percent:100,resets_at:0}];await click({action:'usage-toggle'});await click({action:'usage-toggle'});
 assert(P().includes('<span>Limit reached</span><span>0% left</span>'),'ran out, retry time unknown');
 U[0].accounts=[U[0].accounts[2]];await click({action:'usage-toggle'});await click({action:'usage-toggle'});
 assert(!P().includes('usage-acct')&&P().includes('75% left'),'a single account has no heading');
 await click({action:'usage-toggle'});
 const unow=Math.floor(Date.now()/1000);
 replies.get_usage=[{agent:'codex',connected:true,windows:[{label:'5 hours',used_percent:29,resets_at:unow+3600}],tokens_today:null,note:''},
  {agent:'claude',connected:true,windows:[{label:'Week',used_percent:54,resets_at:unow+86400}],tokens_today:null,note:''},
  {agent:'qwen',connected:true,windows:[],tokens_today:3200000,note:''}];
 await click({action:'tab',tab:'active'});
 assert(P().includes('<span>Codex 71% left</span>')&&P().includes('<span>Claude 46% left</span>')&&P().includes('<span>Qwen 3.2M</span>'),'short collapsed items');
 assert(P().includes('title="Codex CLI: 71% left (5 hours) · resets ')&&P().includes('aria-label="Codex CLI: 71% left'),'full text incl reset in title');
 assert(P().includes('>Codex 71% left<')&&!/M left/.test(P()),'left belongs to limits, not tokens');
 assert(!P().includes('% left ·')&&fs.readFileSync(process.argv[2],'utf8').includes('.usage-mini { flex:1 1 0'),'no reset times in the row, equal shares');
 h=await one({status:'working',jump:true,stuck:true,quiet_for:725});assert(h.includes('No progress for 12m')&&h.includes('data-action="jump"'));
 assert(h.includes('title="Go to terminal"')&&h.includes('aria-label="Go to terminal"')&&!h.includes('>Go to terminal</button>'),'jump is an icon on the card');
 await click({action:'jump',id:'claude:9'});assert.equal(last()[0],'jump_to_agent');
 const R=(ids,rule)=>({...hook(ids),approvals:ids.map(i=>({id:i,tool:'Bash',detail:'cargo test',truncated:false,rule}))});
 await upd([R(['r1'],null)]);assert(!P().includes('approval-always'),'risky: no always');
 replies.approve_always='saved';await upd([R(['r2'],'cargo test')]);assert(P().includes('approval-always'));
 assert(P().includes('>Always</button>')&&P().includes('aria-label="Always allow this')&&P().includes('⌘ Terminal'),'short always, no-jump keeps terminal button');
 await click({action:'open-session',id:'claude:1'});assert(P().includes('Always allow this</button>'),'detail keeps full label');await click({action:'back'});
 await click({action:'approval-always',req:'r2'});assert(T()==='saved'&&!P().includes('data-req'));
 // keys: body stub returns a visible button
 let pressed=0;const btnV={disabled:false,click(){pressed++},getBoundingClientRect:()=>({top:10,bottom:20})};
 els['#panel'].querySelector=q=>q==='#x'?null:q==='.p-body'?{scrollTop:0,querySelector:()=>btnV,getBoundingClientRect:()=>({top:0,bottom:500})}:null;
 els['#panel .p-body']=els['#panel'].querySelector('.p-body');
 replies.answer_approval='ok';const denies=()=>calls.filter(c=>c[0]==='answer_approval').length;
 const key=async(k,o={})=>{for(const f of docH.keydown||[])await f({key:k,metaKey:true,repeat:false,target:{closest:()=>null},preventDefault(){},...o});await tick()};
 const wait=ms=>new Promise(r=>setTimeout(r,ms));
 await upd([R(['k1','k2'],null)]);let n=denies();await key('Backspace');assert.equal(denies(),n,'too new');
 await wait(720);await key('Enter');assert.equal(pressed,1,'approve opens the dialog');assert.equal(denies(),n);
 await key('Backspace',{repeat:true});assert.equal(denies(),n);
 await key('Backspace');assert.equal(denies(),n+1);await key('Backspace');assert.equal(denies(),n+1,'the next request was not seen yet');
 await wait(720);await key('Backspace');assert.equal(denies(),n+2);
 settings.shortcuts=false;await upd([R(['k3'],null)]);await wait(720);await key('Backspace');assert.equal(denies(),n+2,'off');settings.shortcuts=true;
 els['#panel'].querySelector=()=>null;
 replies.daily_summary={date:'d',finished:1,failed:1,seconds:7800,by_agent:[{agent:'codex',count:2,seconds:7800}],items:[{agent:'codex',project:'p',task:'<b>x',elapsed:5,status:'idle',time:'10:00'}]};
 await click({action:'tab',tab:'history'});await click({action:'hist-mode',mode:'today'});assert(P().includes('2h 10m')&&P().includes('&lt;b&gt;x')&&!P().includes('Idle'));
 replies.menubar_state={...st,enabled:true,items:[{...it('w#0',true),watchable:true,watched:true},it('p#0',true)],profiles:[{name:'Work<',active:true}]};
 await click({action:'tab',tab:'menubar'});assert(P().includes('data-watch="w#0" checked')&&!P().includes('data-watch="p#0"')&&P().includes('Work&lt;'));
 replies.menubar_profile_apply=replies.menubar_state;await click({action:'mb-profile-apply',name:'Work<'});assert.deepEqual({...calls.filter(c=>c[0]==='menubar_profile_apply').pop()[1]},{name:'Work<'});

 // inbox + unknown/ended statuses
 const updI=async(s,inbox)=>{await onUpd({payload:{sessions:s,history_count:0,inbox}});await tick()};
 const IB=(id,kind,more={})=>({id,kind,session:'claude:1',agent:'claude',project:'shop<b>',task:'Fix <cart>',detail:'',at:Math.floor(Date.now()/1000)-125,jump:false,...more});
 const work={...base,id:'codex:2',agent:'codex',status:'working',task:'w'};
 await click({action:'tab',tab:'active'});
 await updI([hook(['a']),work],[IB(1,'done'),IB(2,'conflict',{detail:'Claude & Codex both edited <src/app.ts>',jump:true})]);
 assert(P().includes('To review')&&P().includes('Fix &lt;cart&gt;')&&P().includes('&lt;src/app.ts&gt;')&&P().includes('shop&lt;b&gt;')&&!P().includes('<cart>')&&!P().includes('<src/app.ts>'),'inbox escaped');
 assert(P().includes('Finished')&&P().includes('Same file')&&P().includes('2m ago')&&P().includes('aria-label="Dismiss"'));
 assert.equal(P().split('Go to terminal').length-1,1,'jump button only when jump');
 assert(P().includes('data-action="jump" data-id="claude:1"'));
 assert(P().indexOf('data-card="claude:1"')<P().indexOf('To review')&&P().indexOf('To review')<P().indexOf('data-card="codex:2"'),'inbox below waiting cards');
 await updI([work],[IB(1,'done')]);
 assert(P().indexOf('To review')<P().indexOf('data-card="codex:2"'),'inbox above cards when none waiting');
 await updI([],[IB(1,'done')]);
 assert(P().includes('napping')&&P().includes('To review'),'empty state keeps inbox');
 await updI([work],[IB(1,'done')]);await updI([work],[IB(1,'done'),IB(3,'error')]);
 assert(P().includes('Failed'),'partial update notices inbox change');
 await upd([work]);assert(P().includes('To review'),'payload without inbox keeps it');
 await updI([],[1,2,3,4,5,6].map(i=>IB(i,'done')));
 assert.equal(P().split('data-action="inbox-dismiss"').length-1,4,'only 4 rows');assert(P().includes('Show all (6)'));
 await click({action:'inbox-toggle'});assert.equal(P().split('data-action="inbox-dismiss"').length-1,6);
 await click({action:'inbox-toggle'});assert.equal(P().split('data-action="inbox-dismiss"').length-1,4);
 let resD;replies.inbox_dismiss=new Promise(r=>resD=r);
 const d1=click({action:'inbox-dismiss',id:'2'});await tick();
 assert(!P().includes('data-action="inbox-dismiss" data-id="2"'),'row gone on press');
 resD([IB(1,'done')]);await d1;await tick();
 assert(P().includes('data-action="inbox-dismiss" data-id="1"')&&!P().includes('data-id="2"'),'uses returned array');
 replies.inbox_dismiss=new Error('busy');
 await click({action:'inbox-dismiss',id:'1'});
 assert(T()==='busy'&&P().includes('data-action="inbox-dismiss" data-id="1"'),'failed dismiss restores row');
 replies.inbox_clear=[];await click({action:'inbox-clear'});assert(!P().includes('To review'));
 await updI([],[IB(7,'ended')]);assert(P().includes('Ended, not confirmed'));
 replies.inbox_clear=new Error('nope');await click({action:'inbox-clear'});
 assert(T()==='nope'&&P().includes('To review'),'failed clear restores');
 replies.inbox_clear=[];await click({action:'inbox-clear'});
 h=await one({status:'unknown',quiet_for:200});
 assert(h.includes('Not sure')&&h.includes('Open, but quiet for 3m')&&!h.includes('class="bar"')&&!h.includes('Idle')&&!h.includes('Working')&&!h.includes('Done'),'unknown card');
 await click({action:'open-session',id:'claude:9'});
 assert(P().includes('Not sure')&&P().includes('Check its terminal'),'unknown detail');await click({action:'back'});
 h=await one({status:'ended'});
 assert(h.includes('>Ended<')&&h.includes('Closed before reporting a result')&&!h.includes('class="bar"')&&!h.includes('>Done<'),'ended card');
 replies.get_history=[{id:'h1',agent:'claude',model:'m',project:'p',task:'t',elapsed:5,status:'ended',when:'Dec 29, 10:00',result:'Ended, result not confirmed'}];
 await click({action:'tab',tab:'history'});await click({action:'hist-mode',mode:'all'});
 assert(P().includes('>Ended<')&&!P().includes('>Done<'),'history ended');
 replies.daily_summary={date:'d',finished:0,failed:0,seconds:60,by_agent:[],items:[{agent:'codex',project:'p',task:'x',elapsed:5,status:'ended',time:'10:00'}]};
 await click({action:'hist-mode',mode:'today'});
 assert(P().includes('>Ended<')&&!P().includes('chip done'),'today ended');
 settings.menubar='percent';settings.notify_conflict=true;replies.set_setting=settings;
 await click({action:'settings'});
 assert(!P().includes('data-mode="percent"')&&P().includes('data-mode="status" class="on"'),'stored percent shows as status');
 assert(P().includes('data-key="notifyConflict" checked')&&P().includes('Two agents edit the same file')&&P().includes('⌃⌥J'));
 assert(P().includes('Sound when an agent needs you')&&P().includes('finished agents stay silent')&&!P().includes('Play a sound'),'sound label');
 await click({action:'menubar-mode',mode:'count'});
 assert.deepEqual({...calls.filter(c=>c[0]==='set_setting').pop()[1]},{key:'menubar',value:'count'});
 await els['#panel'].h.change({target:{dataset:{key:'notifyConflict'},checked:false,hasAttribute:()=>false}});
 assert.deepEqual({...calls.filter(c=>c[0]==='set_setting').pop()[1]},{key:'notifyConflict',value:false});

 // panel://review
 await upd([R(['rv1'],'cargo test')]);
 await onReview({payload:{session:'claude:1',request:'rv1'}});await tick();
 assert(open()&&els['#modal-root'].innerHTML.includes('cargo test')&&P().includes('data-tab="active"'),'review opens the exact request on Active');
 let ans=calls.filter(c=>c[0]==='answer_approval').length;
 await key('Enter');await key('Backspace');
 assert.equal(calls.filter(c=>c[0]==='answer_approval').length,ans,'review dialog keeps the 700ms guard');
 await key('Escape');assert(!open());
 await onReview({payload:{session:'claude:1',request:'gone'}});await tick();
 assert(!open()&&T()==='Already answered','answered request: toast only');
 await onReview({payload:{session:'claude:1',request:null}});await tick();
 assert(!open()&&T()==='Already answered','no on-screen prompt: toast only');
 const q2={...base,id:'qwen:1',agent:'qwen',status:'waiting',pending_cmd:'Run ls?',terminal:{window_id:'1',tab_index:1,tty:'t'}};
 replies.get_approval={agent:'qwen',project:'p',prompt:'Run ls?',terminal:{window_id:'1',tab_index:1,tty:'t'},supported:true};
 await upd([q2]);
 await onReview({payload:{session:'qwen:1',request:null}});await tick();
 assert(open()&&els['#modal-root'].innerHTML.includes('Run ls?'),'review opens the on-screen prompt');
 ans=calls.filter(c=>c[0]==='respond_approval').length;
 await key('Enter');assert.equal(calls.filter(c=>c[0]==='respond_approval').length,ans,'send dialog keeps the guard');
 await key('Escape');
 await upd([{...q2,status:'working',pending_cmd:null,terminal:null}]);
 await onReview({payload:{session:'qwen:1',request:null}});await tick();
 assert(!open()&&T()==='Already answered','working session: no dialog');

 // menubar count: a failed peek stays silent
 {
  const els2={'#panel':mk(),'#modal-root':mk(),'#toast':mk()};const calls2=[];
  const ctx2={console,setTimeout,clearTimeout,navigator:{},localStorage:ctx.localStorage,setInterval(){},
   document:{querySelector:q=>els2[q],body:mk(),createElement:mk,addEventListener(){}},
   window:{addEventListener(){},__TAURI__:{core:{invoke:async c=>{calls2.push(c);if(c==='menubar_state')throw 'mb down';
    return {get_settings:settings,get_sessions:[],get_history:[],hook_status:{installed:false,files:[]},qwen_hook_status:{installed:false,files:[]},get_rules:[],get_usage:[],get_inbox:[]}[c]}},event:{listen:async()=>{}}}}};
  vm.createContext(ctx2);vm.runInContext(src,ctx2);await tick();
  assert(calls2.includes('menubar_state')&&els2['#panel'].innerHTML.includes('Menu bar')&&!/Menu bar <span/.test(els2['#panel'].innerHTML)&&els2['#toast'].textContent==='','menubar peek failure is silent');
 }
 console.log('UI: all checks passed');})().catch(e=>{console.error(e);process.exit(1)});
