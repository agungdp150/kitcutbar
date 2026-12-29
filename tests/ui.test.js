// Runs the real panel script against a tiny DOM stub.
const fs=require('fs'),vm=require('vm'),assert=require('assert');
const src=fs.readFileSync(process.argv[2],'utf8').match(/<script>([\s\S]*)<\/script>/)[1];
const mk=()=>({dataset:{},style:{setProperty(){}},_c:new Set(),innerHTML:'',textContent:'',scrollTop:0,h:{},
  classList:{add(x){this.s.add(x)},remove(x){this.s.delete(x)},contains(x){return this.s.has(x)},toggle(){},s:new Set()},
  addEventListener(k,f){const o=this.h[k];this.h[k]=o?async e=>{await o(e);await f(e)}:f},querySelector(){return null},querySelectorAll(){return []},appendChild(){}});
const els={'#panel':mk(),'#modal-root':mk(),'#toast':mk()}; const btn={};
els['#modal-root'].querySelector=q=>btn[q]??=mk(); els['#modal-root'].querySelectorAll=q=>[btn[q]??=Object.assign(mk(),{dataset:{msend:'approve'}})];
let onUpd,calls=[],replies={};
const base={agent:'claude',model:'m',project:'p<b>',path:'/p',task:'t',todos:[],step:'s',elapsed:1,log:[],terminal:null,pending_cmd:null,approvals:[]};
const hook=n=>({...base,id:'claude:1',status:'waiting',approvals:n.map(i=>({id:i,tool:'Bash',detail:'rm <x> '+i,truncated:i==='long'}))});
let sessions=[hook(['a','b'])];
const settings={approvals:true,shortcuts:true,rules:true,agents:{},poll:2};
const ctx={console,setTimeout,clearTimeout,navigator:{},localStorage:{getItem(){},setItem(){}},
 document:{querySelector:q=>els[q],body:mk(),createElement:mk,addEventListener(k,f){(docH[k]??=[]).push(f)}},
 setInterval(){}};const docH={};const winH={};ctx.window={addEventListener(k,f){winH[k]=f},__TAURI__:{core:{invoke:async(c,a)=>{calls.push([c,a]);if(c in replies){const r=replies[c];if(r instanceof Error)throw r.message;return r}
  return {get_settings:settings,get_sessions:sessions,get_history:[],hook_status:{installed:true,files:[]},qwen_hook_status:{installed:false,files:[]},get_rules:[],get_usage:[],answer_approval:'ok',respond_approval:'ok'}[c]}},event:{listen:async(n,f)=>{if(n==='state://updated')onUpd=f}}}};
vm.createContext(ctx);vm.runInContext(src,ctx);
const tick=()=>new Promise(r=>setTimeout(r,5)); const P=()=>els['#panel'].innerHTML, open=()=>els['#modal-root'].classList.contains('open'), T=()=>els['#toast'].textContent;
const click=async d=>{const el={dataset:d};await els['#panel'].h.click({target:{classList:{contains:()=>false},closest:q=>q==='[data-action]'?el:null},stopPropagation(){}});await tick()};
const upd=async s=>{await onUpd({payload:{sessions:s,history_count:0}});await tick()};
(async()=>{await tick();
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
 let h=await one({status:'idle',elapsed:94});assert(!h.includes('class="bar"')&&h.includes('Last run'),'idle: no bar');
 h=await one({status:'working'});assert(h.includes('indet'));
 h=await one({status:'waiting'});assert(!h.includes('class="bar"')&&h.includes('answer in the terminal'));
 h=await one({status:'idle',todos:[{label:'a',done:true},{label:'b',done:false}]});assert(h.includes('width:50%')&&!h.includes('indet'));
 for(const st of ['idle','working']){await one({status:st});await click({action:'open-session',id:'claude:9'});assert.equal(P().includes('indet'),st==='working','detail '+st);await click({action:'back'});}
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
 await click({action:'usage-toggle'});
 h=await one({status:'working',jump:true,stuck:true,quiet_for:725});assert(h.includes('No progress for 12m')&&h.includes('data-action="jump"'));
 await click({action:'jump',id:'claude:9'});assert.equal(last()[0],'jump_to_agent');
 const R=(ids,rule)=>({...hook(ids),approvals:ids.map(i=>({id:i,tool:'Bash',detail:'cargo test',truncated:false,rule}))});
 await upd([R(['r1'],null)]);assert(!P().includes('approval-always'),'risky: no always');
 replies.approve_always='saved';await upd([R(['r2'],'cargo test')]);assert(P().includes('approval-always'));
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
 console.log('UI: all checks passed');})().catch(e=>{console.error(e);process.exit(1)});
