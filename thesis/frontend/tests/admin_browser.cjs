// Run after npm run build with Playwright on NODE_PATH. All browser requests are intercepted.
const {chromium}=require("playwright");
const fs=require("node:fs");
const path=require("node:path");
const assert=require("node:assert/strict");
const origin="http://127.0.0.1:19807";
const stamp=new Date().toISOString();
const session={user:"admin",admin:true,must_change:false};
const model=(name,display_name,variant)=>({name,display_name,variant,enabled:true,archived:false,
  size_bytes:931726512,sha256:"c".repeat(64),runtime:"llama-local"});
const entry={filename:"Qwen3-4B-Q4.gguf",display_name:"Qwen3-4B",variant:"Q4_K_M",size_bytes:2147483648};
const catalog={
  models:[model("qwen06","Qwen3-0.6B","Q8_0"),model("qwen17","Qwen3-1.7B","Q8_0"),model("qwen8","Qwen3-8B","Q4_K_M")],
  runtimes:[{id:"llama-local",size_bytes:829000000,models:["qwen06","qwen17","qwen8"],files:34,automatic:true}],
  imports:[entry],job:null,inbox:"~/inference-lab/imports"
};
const status=()=>({...session,online:true,simulation:false,policy:"cost",timeout_s:120,limit:1,queued:1,running:1,
  labels:Object.fromEntries(catalog.models.map(m=>[m.name,m])),
  gpu:{name:"模拟显卡 · UI 测试",total_mib:16384,free_mib:13200,reserve_mib:512},
  models:catalog.models.filter(m=>m.enabled).map((m,i)=>({...m,state:m.name==="qwen06"?"busy":"absent",mib:[1730,2870,5800,3980][i],
  load_ms:i?null:1530,slots:1,used:i?0:1})),tasks:[],stats:{}});
const row={completed:8,submitted:10,users:3,warm_hits:5,warm_known:8,failed:1,cancelled:1,
  loads:3,prewarms:2,unloads:1,evictions:1,input_tokens:200,output_tokens:1890,avg_wait_ms:2000,avg_load_ms:1450,
  avg_generation_ms:280,avg_total_ms:4120,throughput_rps:.135};
const stats={as_of:stamp,summary:row,policies:["fifo","warm","cost"].map((policy,i)=>({...row,policy,avg_wait_ms:[5288,3502,2820][i]})),
  models:catalog.models.map(m=>({...row,model:m.name})),samples:[20,22,22,41,44,44,43,43,68,66,40,40,41,45,71,72,72,30].map((pct,i)=>({
    at:new Date(Date.now()-(18-i)*10000).toISOString(),used_mib:Math.round(16384*pct/100),total_mib:16384})),peak_mib:11796};
const records=["running","queued","succeeded","cancelled"].map((state,i)=>({
  id:"T"+i,user:"tester"+i,model:catalog.models[i%3].name,state,kind:"infer",policy:"cost",created_at:stamp,
  wait_ms:2400,load_ms:i===2?1590:null,generation_ms:i===2?130:null,total_ms:4120,warm:i===2?false:null,
  prompt:"should never appear",answer:"hidden answer"}));
const issues=[];
async function handle(r) {
  const u=new URL(r.request().url());
  assert.equal(u.origin,origin);
  if(!u.pathname.startsWith("/api/")){
    const file=u.pathname==="/"?"index.html":u.pathname.slice(1);
    assert.match(file,/^(?:index\.html|assets\/[\w.-]+\.(?:js|css))$/);
    return r.fulfill({path:path.resolve("dist",file)});
  }
  const input=r.request().postDataJSON();
  let json={ok:true};
  switch(u.pathname.slice(5)){
    case "session":json=session;break;
    case "status":json=status();break;
    case "admin/catalog":
      if(input){
        const m=catalog.models.find(m=>m.name===input.name);
        switch(input.action){
          case "edit":m.display_name=input.display_name;break;
          case "disable":case "enable":m.enabled=input.action==="enable";break;
          case "archive":case "restore":m.archived=input.action==="archive";break;
          default:throw new Error("Unknown action");
        }
      }else json=catalog;
      break;
    case "admin/download":
      assert.equal(input.filename,"sample.gguf");
      catalog.job={kind:"download",state:"running",received:128,total:256,message:"模拟下载",filename:input.filename};
      break;
    case "admin/download/cancel":catalog.job.state="cancelled";break;
    case "admin/import":
      assert.equal(input.runtime,"llama-local");assert.equal(input.variant,entry.variant);
      catalog.models.push(model(input.name,input.display_name,input.variant));break;
    case "admin/tasks":
      const items=records.filter(r=>u.searchParams.get("state")==="all"||r.state===u.searchParams.get("state"));
      json={items,total:items.length};
      break;
    case "admin/analytics":json=stats;break;
    case "admin/trials":
      json={schema:1,source:"measurement",gpu:"模拟显卡 · UI 测试",total_mib:16384,budget_mib:3200,
        rounds:3,started_utc:stamp,finished_utc:stamp,models:["M1","M2"],load_pattern:["M2","M2","M1","M1","M2","M2"],
        model_labels:{M1:"小模型 · Q8_0",M2:"中模型 · Q8_0"},
        policies:["fifo","warm","cost"].map((policy,i)=>({policy,tasks:18,succeeded:18,warm:9,cold:9,evictions:6,
          mean_wait_ms:(3-i)*1500,p95_wait_ms:8200,mean_total_ms:4700,p95_total_ms:9300,mean_load_ms:900,
          throughput_rps:.45,peak_used_mib:2800}))};
      break;
    default:throw new Error("Unexpected API "+u.pathname);
  }
  await r.fulfill({json});
}
(async()=>{
 const browser=await chromium.launch({channel:"chrome",headless:true});
 try{
   const page=await browser.newPage({viewport:{width:1440,height:900},locale:"zh-CN"});
   await page.route("**/*",r=>handle(r).catch(e=>{issues.push(e.message);return r.abort()}));
   page.on("pageerror",e=>issues.push(e.message));
   page.setDefaultTimeout(5000);
   const click=name=>page.getByRole("button",{name,exact:true}).first().click();
   const visible=selector=>page.locator(selector).first().waitFor();
   const text=s=>page.getByText(s,{exact:true}).first().waitFor();
   const confirm=async()=>{
     await page.locator(".el-dialog .edit button[type=submit]").click();
     await page.locator(".el-dialog").first().waitFor({state:"hidden"});
   };
   const shot=async name=>{
     await page.waitForTimeout(250);
     assert(await page.evaluate(()=>document.documentElement.scrollWidth<=innerWidth));
     await page.screenshot({path:"screens/test-"+name+".png",fullPage:true});
   };
   fs.mkdirSync("screens",{recursive:true});
   await page.goto(origin);
   await visible("#model");
   assert.equal(await page.locator("#model option").first().textContent(),"Qwen3-0.6B · Q8_0");
   assert.equal(await page.inputValue("#model"),"qwen06");
   await shot("work");
   await click("模型管理");await text(entry.filename);await shot("catalog");
   await click("下架");await text("请先在调度工作台回收该模型实例。");
   assert(await page.locator(".el-dialog button[type=submit]").isDisabled());
   await click("取消");
   await click("编辑");await page.fill("#display-name","Qwen3-0.6B Lab");await confirm();await visible("td:has-text('Qwen3-0.6B Lab')");
   await page.locator("tbody tr").filter({hasText:"qwen17"}).getByText("下架").click();await confirm();await visible("td .badge:has-text('已下架')");
   await click("归档");await confirm();await visible("td .badge:has-text('已归档')");
   await click("恢复");await confirm();await visible("td .badge:has-text('已下架')");
   await click("上架");await confirm();await text("上架请求已提交。");
   await click("链接下载");
   await page.fill("#model-url","https://huggingface.co/example/test/resolve/main/sample.gguf");
   assert.equal(await page.inputValue("#model-file"),"sample.gguf");
   await page.fill("#model-digest","a".repeat(64));await confirm();
   await visible("progress");assert.equal(await page.locator("progress").getAttribute("value"),"50");
   await click("取消下载");await text("已取消");
   await click("导入模型");await visible("#model-id");await shot("import");await confirm();await visible("td .model-sub:has-text('Qwen3-4B-Q4')");
   await click("运行环境");await text("llama-local");await shot("runtime");
   await click("计算节点");await text("本机计算节点");await shot("node");
   await click("全局任务");await text("tester0");await shot("tasks");
   assert(!/should never appear|hidden answer/.test(await page.locator("body").innerText()));
   await page.selectOption("[aria-label='任务状态']","queued");await text("共 1 条");
   await click("对照实验");await visible(".pattern");await shot("trials");
   await text("小模型 · Q8_0");
   await page.selectOption("[aria-label='对照指标']","p95_wait_ms");
   assert.equal(await page.locator(".bar-line b").first().innerText(),"8.20 s");
   await page.setViewportSize({width:390,height:844});await shot("mobile-trials");
   await page.setViewportSize({width:1440,height:900});
   await click("运行统计");await visible(".bars");await visible(".plot svg");await shot("analytics");
   await page.selectOption("[aria-label='统计时段']","hour");await visible(".bars");
   assert((await page.locator("a.download").getAttribute("href")).includes("since="));
   await page.setViewportSize({width:390,height:844});await shot("mobile-analytics");
   await click("展开菜单");await click("模型管理");await text(entry.filename);await shot("mobile-catalog");
   await click("导入模型");await visible("#model-id");await shot("mobile-import");
   session.admin=false;await page.reload();await visible("#model");
   assert.equal(await page.locator("nav button").count(),3);assert.equal(await page.locator("#policy").count(),0);
   assert.deepEqual(issues,[]);
   console.log("PASS: mocked admin UI, display names, model lifecycle, download, runtime, import, tasks, analytics, mobile layouts and student access.");
 }finally{await browser.close()}
})().catch(e=>{console.error(e,issues);process.exitCode=1});
