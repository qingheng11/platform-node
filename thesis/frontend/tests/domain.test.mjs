import assert from "node:assert/strict";
import { test } from "node:test";
import { validPassword, validPrompt, validUser, byteLength, number, time, memory, pending, canCancel, canUnload } from "../src/domain.ts";
import { api } from "../src/api.ts";
import { lanHttp, reusePercent, sampleMemory, validDailyLimit, remaining, settingsError, budgetBlocked } from "../src/domain.ts";

test("an experiment budget excludes oversized or unknown models but allows exact fits",()=>{
  assert(!budgetBlocked({mib:null},0));
  assert(budgetBlocked({mib:null},3200));
  assert(budgetBlocked({mib:3201},3200));
  assert(!budgetBlocked({mib:3200},3200));
});

test("daily quota distinguishes no limit, no balance and limits lowered after submissions",()=>{
  assert.equal(remaining({used:8,daily_limit:0}),null);
  assert.equal(remaining({used:8,daily_limit:8}),0);
  assert.equal(remaining({used:8,daily_limit:2}),0);
  assert.equal(remaining({used:1,daily_limit:10}),9);
  for(const value of [0,1,10000])assert(validDailyLimit(value));
  for(const value of [-1,10001,1.3,true,null,""])assert(!validDailyLimit(value));
});

test("settings require valid time limits and budget for the models already on the card",()=>{
  const gpu={total_mib:16384,charged_mib:2048};
  const defaults={timeout_s:120,max_wait:30,idle_s:600,reserve_mib:512,budget_mib:0};
  const validate=(changes)=>settingsError({...defaults,...changes},gpu);
  assert.equal(validate({}),"");
  assert.equal(validate({budget_mib:2048,max_wait:0,idle_s:10}),"");
  assert.equal(validate({budget_mib:15872,max_wait:119}),"");
  for(const invalid of [{budget_mib:2047},{budget_mib:15873},{idle_s:601},{idle_s:9},
    {timeout_s:1801},{timeout_s:9},{timeout_s:60.5},{max_wait:120},{max_wait:-1},{max_wait:""},
    {reserve_mib:8193},{reserve_mib:-1},{reserve_mib:null}])assert(validate(invalid));
  assert(settingsError({...defaults,budget_mib:255},{...gpu,charged_mib:0}));
});

test("only LAN HTTP requires a cleartext notice", () => {
  assert(lanHttp("http:", "192.168.10.50"));
  for (const host of ["127.0.0.1","localhost","[::1]"]) assert(!lanHttp("http:",host));
  assert(!lanHttp("https:","192.168.10.50"));
});

test("reuse ignores unknown results and distinguishes zero hits from no data", () => {
  assert.equal(reusePercent({warm_hits:0,warm_known:0}),null);
  assert.equal(reusePercent({warm_hits:0,warm_known:1}),0);
  assert.equal(reusePercent({warm_hits:1,warm_known:3,completed:10}),33.3);
  assert.equal(reusePercent({warm_hits:3,warm_known:2}),null);
});

test("memory series covers the last minute without connecting stale samples", () => {
  const gpu={total_mib:8192,free_mib:6144,reserve_mib:512};
  let series=[];
  for(let t=0;t<=80000;t+=4000)series=sampleMemory(series,gpu,t);
  assert.equal(series.length,16);
  assert.deepEqual(series[0],{at:20000,used:2048,pct:25});
  assert.equal(sampleMemory(series,gpu,90000).length,1);
  assert.deepEqual(sampleMemory(series,{...gpu,free_mib:null},82000),[]);
});

test("local account constraints", () => {
  assert(validUser("a1_z-9"));
  assert(validUser("z".repeat(32)));
  for (const bad of ["a","1aa","a.a","Test","甲乙丙","abc ","z".repeat(33)]) assert(!validUser(bad));
  assert(validPassword("界".repeat(12)));
  assert(validPassword("界".repeat(128)));
  for (const bad of [" ".repeat(12),"a".repeat(11),"a".repeat(129),"a".repeat(12)+"\0"]) assert(!validPassword(bad));
});

test("UTF-8 boundaries", () => {
  assert.equal(byteLength(" 你好 "),6);
  assert(validPrompt("好".repeat(682)+"ab"));
  assert(!validPrompt("好".repeat(683)));
  assert(!validPrompt("  "));
  assert(!validPrompt("test\0"));
});

test("missing telemetry is distinct from zero and reserves cannot go negative", () => {
  assert.equal(number(null),"—");
  assert.equal(time(null),"—");
  assert.equal(time(0),"0 ms");
  assert.equal(number(0),"0");
  const gpu={total_mib:8192,free_mib:256,reserve_mib:512};
  const m=memory(gpu);
  assert.equal(m.usable,0);
  assert.equal(m.freePct+m.usedPct+m.reservePct,100);
  assert.equal(memory({...gpu,free_mib:null}).usable,null);
});

test("in-flight and model controls exclude conflicting actions", () => {
  assert(pending({state:"cancelling"}));
  assert(!canCancel({state:"cancelling"}));
  assert(canCancel({state:"queued"}));
  assert(!pending({state:"unknown"}));
  assert(!canUnload({state:"idle",used:1}));
  assert(!canUnload({state:"loading",used:0}));
  assert(canUnload({state:"idle",used:0}));
});

test("mutations use same-origin JSON body, required request header and no redirects", async t => {
  const calls=[];
  t.mock.method(globalThis,"fetch",async (path,options)=>{
    calls.push({path,options});
    return new Response(JSON.stringify({ok:true}));
  });
  const input={user:"student1",password:"test-only-value"};
  await api("session");
  await api("login",input);
  await api("users/student1",{enabled:false},"PATCH");
  assert.equal(calls[0].options.body,undefined);
  assert.equal(calls[1].path,"/api/login");
  assert.equal(calls[2].options.method,"PATCH");
  assert.deepEqual(JSON.parse(calls[1].options.body),input);
  for (const {options} of calls.slice(1)){
    assert.equal(options.headers["X-Lab-Request"],"1");
    assert.equal(options.headers["Content-Type"],"application/json");
    assert.equal(options.credentials,"same-origin");
    assert.equal(options.redirect,"error");
  }
});

test("API detail is surfaced and an uncertain submission is never replayed", async t => {
  const request=t.mock.method(globalThis,"fetch",async ()=>new Response(JSON.stringify({detail:"请先登录。"}),{status:401}));
  await assert.rejects(api("status"),e=>e.status===401&&e.message==="请先登录。");
  request.mock.mockImplementation(async ()=>{throw new TypeError("network")});
  await assert.rejects(api("tasks",{prompt:"hello",model:"test"}),e=>e.status===0&&e.message.includes("避免重复提交"));
  assert.equal(request.mock.callCount(),2);
});
