// SPDX-License-Identifier: GPL-3.0-only
// Exercise the shipped inline script, with no microphone, audio device or network.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import vm from 'node:vm';

const src = readFileSync(new URL('../apps/yunxi-agent/src/jarvis/ui.rs',import.meta.url),'utf8');
const js = src.match(/<script>([\s\S]+)<\/script>/)?.[1];
assert.ok(js && js.includes('function connectSse()'));
const pending = [], timers = new Map(), spoken = [], calls = [], controls = new Map();
const element = () => ({
  style:{},value:'',classList:{add(){},remove(){}},append(){},appendChild(){},addEventListener(){},
});
const document = {createElement:element,addEventListener(){},getElementById(id){
  if(!controls.has(id)) controls.set(id,element());
  return controls.get(id);
}};
let timerId = 0;
const response = data => ({ok:true,json:async()=>data,headers:{get:()=> 'application/json'}});
const here = vm.createContext({
  document, location:{hash:''}, localStorage:{getItem(){return ''},setItem(){}},
  window:{speechSynthesis:{speak(u){spoken.push(u.text);u.onend()},cancel(){}},SpeechRecognition:class {start(){}}},
  SpeechSynthesisUtterance:class {constructor(text){this.text=text}},
  EventSource:class {close(){}},URLSearchParams,AbortController,console,
  setInterval(){},setTimeout(fn,ms){timers.set(++timerId,{fn,ms});return timerId},
  clearTimeout(id){timers.delete(id)},
  async fetch(url,options){
    calls.push(url);
    if(url.endsWith('/tts'))return response({mode:'browser_speech_synthesis',text:JSON.parse(options.body).text});
    if(url.endsWith('/audio'))return response({reply:'audio',reply_id:'r3'});
    if(url.includes('/status'))return {ok:false};
    if(url.includes('/rooms?'))return new Promise(resolve=>pending.push(data=>resolve(response(data))));
    throw Error('unexpected fetch '+url);
  },
});
const run = code => vm.runInContext(code,here);
run(js);
run("token='fixture';autoTtsEnabled=true;currentRoom='A';connectSse()");
const emit=(room_id,event_id,text)=>run('es').onmessage({data:JSON.stringify({room_id,kind:'reply',event_id,at_ms:500,text})});
const rooms=(id, title='Example', messages=[],reset=true)=>({rooms:[{meta:{id,title},messages,reset,count:messages.length}],brain_log:[]});
emit('B','r0','wrong');
emit('A','r1','A one');
emit('A','r2','A two');
emit('A','r2','duplicate');
await run('playback');
assert.deepEqual(spoken,['A one','A two'],'selected room and distinct event ids only');
const scheduled=[...timers.values()].filter(t=>t.ms===100);
assert.equal(scheduled.length,1,'burst coalesced');
const active=scheduled[0].fn();
assert.equal(pending.length,1);
pending.shift()(rooms('A','one',[{id:'m1',role:'peer',text:'first'}]));
await active;
assert.equal(calls.filter(s=>s.includes('/status')).length,0);
const stale=run('refreshRooms()'), fresh=run('refreshRooms()');
assert.match(calls.at(-1),/after=m1/);
pending.pop()(rooms('A','latest',[{id:'m2',role:'peer',text:'next'}],false));
await fresh;
pending.shift()(rooms('A','stale'));
await stale;
assert.equal(run('roomsCache.A.meta.title'),'latest','late refresh discarded');
assert.equal(run('roomsCache.A.messages.length'),2);
await run('toggleVoiceInput()');
run("speechRec.onresult({results:[[{transcript:'test'}]]});speechRec.onend()");
await new Promise(setImmediate);
emit('A','r3','audio');
await run('playback');
assert.deepEqual(spoken,['A one','A two','audio'],'HTTP and SSE speak once');
pending.shift()(rooms('A'));
await new Promise(setImmediate);
emit('A','r4','stale audio');
run("changeRoom('B')");
await new Promise(setImmediate);
assert.deepEqual(spoken,['A one','A two','audio'],'room switch stops outstanding speech');
const reports=[];
let answer='0', approve=true;
Object.assign(here,{
  prompt:()=>answer,confirm:()=>approve,alert(){},
  fetch:async(url,options)=>{
    if(url.endsWith('/report')||url.endsWith('/correction'))reports.push([url,JSON.parse(options.body)]);
    return response({matched:true});
  }
});
run("refreshAll=()=>{};currentRoom='B';roomsCache.B={feedback_id:'primary',messages:[{role:'yunxi',id:'primary',text:'one'},{role:'yunxi',id:'other',text:'two'}]}");
await run('sendCorrection()');
assert.equal(reports[0][1].reply_id,'primary','correction follows exact eligible id');
const reconcile=()=>run("reconcile({room_id:'qq:private:5',id:'old',attempt:2,status:'unknown'},true)");
await reconcile();
answer='-178';
approve=false;
await reconcile();
assert.equal(reports.length,1,'invalid id and unconfirmed decisions do nothing');
approve=true;
await reconcile();
assert.deepEqual(reports[1],['/api/jarvis/outbox/report',{id:'old',attempt:2,status:'confirmed',platform_message_id:-178,detail:'控制台人工核对'}]);
await run("reconcile({room_id:'qq:private:5',id:'old',attempt:2,status:'unknown'},false)");
assert.equal(reports[2][1].status,'failed');
assert.equal(reports[2][1].platform_message_id,null);
console.log('PASS selected room, same-ms, voice + SSE, coalescing, cursor, late response, room switch, correction and manual receipts');
