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
// 对接发消息、SSE 和房间游标。结算只刷新状态，同一事件不成为第二次发送或播报。
const label=()=>document.getElementById('turnStatus').textContent;
const state=(id,value)=>{
  const snapshot=rooms(id);
  snapshot.rooms[0].turn_state=value;
  return snapshot;
};
const refreshEvent=async(value)=>{
  const timer=timers.get(run('refreshTimer'));
  assert.ok(timer,'SSE schedules a refresh');
  const done=timer.fn();
  assert.equal(pending.length,1);
  pending.shift()(state('B',value));
  await done;
};
const originalFetch=here.fetch;
let submissions=0;
here.fetch=async(url,opts)=>{
  if(url.endsWith('/messages')){
    assert.equal(url,'/api/jarvis/rooms/B/messages');
    assert.ok(JSON.parse(opts.body).message_id);
    submissions++;
    return response({queued:true});
  }
  return originalFetch(url,opts);
};
document.getElementById('chatInput').value='再说一件事';
await run('sendRoomMsg({preventDefault(){}})');
assert.match(label(),/已排队/,'HTTP reports the queue immediately');
pending.shift()(state('B','queued'));
await new Promise(setImmediate);
const settled=()=>run('es').onmessage({data:JSON.stringify({room_id:'B',kind:'turn_settled',event_id:'done'})});
settled();
await refreshEvent('queued');
assert.match(label(),/已排队/,'older completion cannot clear the next input');
settled();
await refreshEvent('running');
assert.match(label(),/正在处理/);
const previousStream=run('es');
run('connectSse()');
previousStream.onmessage({data:JSON.stringify({room_id:'B',kind:'reply',event_id:'old',text:'旧连接'})});
await run('playback');
assert.equal(run('refreshTimer'),null,'ignore closed stream');
run('es.onopen()');
await refreshEvent('timeout');
assert.match(label(),/超时/,'reconnect catches a missed timeout');
settled();
await refreshEvent('idle');
assert.equal(label(),'','finish clears the selected room only');
assert.equal(submissions,1,'never resubmit queued messages');
assert.deepEqual(spoken,['A one','A two','audio'],'state notifications never produce speech');
// HTTP 有可能晚于此轮真正的结算事件，不能重新挂起已经完成的提示。
let completePost;
here.fetch=(url,opts)=>url.endsWith('/messages')
  ? new Promise(resolve=>{completePost=resolve}) : originalFetch(url,opts);
document.getElementById('chatInput').value='慢回执';
const latePost=run('sendRoomMsg({preventDefault(){}})');
settled();
await refreshEvent('idle');
completePost(response({queued:true}));
await latePost;
assert.equal(label(),'','late POST did not replace the settled state');
pending.shift()(state('B','idle'));
await new Promise(setImmediate);
let audioRequests=0;
here.fetch=async(url,opts)=>{
  if(!url.endsWith('/audio'))return originalFetch(url,opts);
  audioRequests++;
  return response({queued:true});
};
const finishRecording=()=>run("speechRec.onresult({results:[[{transcript:'语音排队'}]]});speechRec.onend()");
await run('toggleVoiceInput()');
finishRecording();
await new Promise(setImmediate);
assert.match(label(),/已排队/,'voice reports the same queue');
pending.shift()(state('B','queued'));
await new Promise(setImmediate);
await run('toggleVoiceInput()');
run("token='changed'");
finishRecording();
await new Promise(setImmediate);
assert.equal(audioRequests,1,'do not attach a recording to a new credential');
console.log('PASS queued room, completion, stale stream, reconnect and timeout');
// Render the real dashboard with a status response, without any live connections.
async function dashboard(fields) {
  here.fetch = async url => {
    if (url.includes('/rooms?')) return response(rooms('B'));
    assert.ok(url.includes('/status?'));
    return response({
      llm: {}, metrics: {}, reminders: [], neural_suite: {dpo_records_count: 2},
      host: {cpu_percent: 0, mem_used_percent: 0, disk_max_used_percent: 0},
      ...fields,
    });
  };
  await run('refreshAll()');
  return document.getElementById('jepaBox').innerHTML;
}
const abstained = await dashboard({
  last_naturalness: 0.5,
  last_naturalness_assessment: {raw: 0.98, without_density_bonus: 0.01, abstained: true},
});
assert.match(abstained, /未判定（原分 98\.0%，去除数字及字母加分后 1\.0%）/);
assert.match(abstained, /观察及纠错记录 2 条/);
assert.doesNotMatch(abstained, /50%（仅观察）|DPO样本/);
assert.match(await dashboard({last_naturalness: 0.71}), /71%（仅观察）/);
assert.match(await dashboard({}), /待发声/);
console.log('PASS naturalness abstention, observations and missing fields');

const measured = await dashboard({
  model_http: {totals: {
    attempts: 12, reply_attempts: 10, empty_content: 2, truncated: 3,
    reasoning_tokens: 1200, reasoning_checked: 4, reasoning_exhausted: 1,
    retries: 3, retry_succeeded: 2, retry_duration_ms: 73,
  }},
  naturalness_comparison: {version: 52, confirmed: 5, serving_decided: 1,
    comparison_decided: 4, last: 'unnatural'},
});
assert.ok(measured.includes('空正文 20.0%（2/10） · 长度截断 3 次'));
assert.ok(measured.includes('1200 token · 耗尽输出额度 25.0%（1/4）'));
assert.ok(measured.includes('3 次 · 恢复 2 次 · 累计 73 ms'));
assert.ok(measured.includes('v52 · 在役覆盖 20.0%（1/5） · 对照覆盖 80.0%（4/5） · 最近对照 偏生硬'));
const absent = await dashboard({model_http: {totals: {reasoning_checked: 0, reasoning_exhausted: 0}}});
assert.ok(absent.includes('耗尽输出额度 暂无可核对样本'));
assert.ok(absent.includes('暂无已确认发言'));
assert.doesNotMatch(absent, /NaN%|Infinity%/);
console.log('PASS distinct reply, reasoning, retry and diagnostic coverage denominators');

const prediction = {last_turn_eou: {predicted_wait_ms: 2713}};
const withDelay = scheduled_wait_ms => dashboard({
  ...prediction, last_turn_pacing: {scheduled_wait_ms},
});
assert.match(await withDelay(700), /模型预测 2713 ms · 计划等待 700 ms/);
assert.match(await withDelay(0), /计划等待 0 ms/);
assert.match(await withDelay(null), /模型预测 2713 ms · 未排期/);
assert.doesNotMatch(await dashboard(prediction), /计划等待|未排期/);
console.log('PASS raw turn prediction, scheduled delay, immediate and cancelled turns');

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
