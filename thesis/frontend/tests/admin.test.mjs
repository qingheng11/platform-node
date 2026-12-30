import assert from "node:assert/strict";
import { test } from "node:test";
import {activeModels,modelTitle,modelOptions} from "../src/domain.ts";
import {fileSize,stageOf,validFile,validDigest,validId,validDisplay,validLink,downloadFile,suggestId,sinceTime,chartPaths} from "../src/admin.ts";

test("catalog stages and user-facing names retain stable request IDs",()=>{
  const m={name:"qwen06",display_name:"Qwen3-0.6B",variant:"Q8_0",enabled:true};
  assert.equal(modelTitle(m.name,m),"Qwen3-0.6B · Q8_0");
  assert.equal(modelTitle("unknown"),"unknown");
  const archived={...m,enabled:false,archived:true};
  assert.equal(stageOf(archived),"archived");
  assert.equal(stageOf({...m,enabled:false}),"offline");
  assert.equal(stageOf(m),"published");
  assert.deepEqual(activeModels([archived,m]),[m]);
  assert.deepEqual(modelOptions([m,{...m,name:"alias"}]).map(x=>x.title),["Qwen3-0.6B · Q8_0 · qwen06","Qwen3-0.6B · Q8_0 · alias"]);
});
test("file and model identifiers have distinct boundaries",()=>{
  assert.equal(suggestId("qwen3 8B.gguf"),"qwen3-8B");
  assert.equal(suggestId("...模型-Qwen_8B.gguf"),"Qwen_8B");
  assert(validId("a".repeat(48)));
  assert(!validId("a".repeat(49)));
  assert(validDisplay("千问 · 8B"));
  assert(!validDisplay("a\nb"));
  assert(!validDisplay("问".repeat(97)));
  assert(validFile("a".repeat(117)+".gguf"));
  assert(!validFile("a".repeat(118)+".gguf"));
  for(const input of ["../external.gguf","a\\b.gguf",".cache.gguf","a.bin","ab cd.gguf"])
    assert(!validFile(input));
  assert(validDigest("Ab50".repeat(16)));
  assert(!validDigest("g".repeat(64)));
  assert.equal(fileSize(0),"0 B");
  assert.equal(fileSize(1024**3),"1.00 GiB");
  assert.equal(fileSize(null),"—");
});
test("recognize only supported public model links",()=>{
  const url="https://huggingface.co/user/project/resolve/main/model.gguf";
  assert(validLink(url));
  assert.equal(downloadFile(url+"?download=true"),"model.gguf");
  assert(validLink("https://modelscope.cn/models/user/project/resolve/master/dir/m.gguf"));
  for(const link of ["http://huggingface.co/user/project/resolve/main/model.gguf","https://example.test/m.gguf",
      "https://huggingface.co/user/project/blob/main/model.gguf",url+"?token=secret",url+"#fragment",url.replace("https://","https://name@")])
    assert(!validLink(link));
});
test("report times use UTC and unavailable GPU values are excluded",()=>{
  const now=Date.parse("2026-12-01T03:00:00Z");
  assert.equal(sinceTime("all","",now),"");
  assert.equal(sinceTime("hour","",now),"2026-12-01T02:00:00.000Z");
  assert.equal(sinceTime("day","",now),"2026-11-30T03:00:00.000Z");
  assert.equal(sinceTime("custom","",now),null);
  assert.equal(sinceTime("custom","2026-12-02T12:00:00Z",now),null);
  assert.deepEqual(chartPaths([]),[]);
  const point=(t,used_mib)=>({at:new Date(t).toISOString(),used_mib,total_mib:1024});
  assert.deepEqual(chartPaths([point(0,0),point(1000,2048),point(2000,512)]),[{x:0,y:100},{x:600,y:50}]);
});
