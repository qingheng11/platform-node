<script setup lang="ts">
import {computed, onUnmounted, ref, shallowRef, watch} from "vue";
import {ElAlert, ElButton, ElDialog, ElIcon, ElInput} from "element-plus";
import {Box, Collection, Cpu, Download, FolderOpened, Refresh, Search} from "@element-plus/icons-vue";
import {api, ApiError} from "./api";
import {fileSize, stageOf, suggestId, validFile, validDigest, validId, validDisplay, downloadFile, validLink,
  type Artifact, type Candidate, type Catalog, type CatalogAction, type Stage} from "./admin";
import {gib, label, known, modelTitle, type Sample, type Status} from "./domain";
import Overview from "./Overview.vue";

const props=defineProps<{tab:"catalog"|"runtimes"|"node";data:Status;fresh:boolean;samples:Sample[];refreshId:number}>();
const emit=defineEmits<{expired:[error:ApiError];changed:[];navigate:[key:"home"|"catalog"|"runtimes"]}>();
const catalog=shallowRef<Catalog>();
const reading=ref(false),working=ref(false),freshCatalog=ref(false);
const notice=ref(""),error=ref(""),formError=ref(""),search=ref("");
const stage=ref<Stage|"all">("all");
const stages={all:"全部",published:"已上架",offline:"已下架",archived:"已归档"};
const options={
  enable:["上架","上架后，所有用户都可以选择这个模型提交推理任务。"],
  disable:["下架","下架后用户无法选择这个模型，模型文件和任务记录仍会保留。"],
  archive:["归档","归档后从常用目录移除。可从「已归档」恢复，文件仍保留在服务器上。"],
  purge:["永久清理","仅删除本实验室登记的模型副本，保留导入源文件、运行环境和任务历史。清理后无法直接恢复，需使用新标识重新导入。"],
  restore:["恢复","恢复后模型处于下架状态，确认配置无误后可再次上架。"],
  edit:["编辑","修改名称不影响模型标识、量化版本或运行环境。"],
  import:["确认导入","导入后系统会校验文件、评估显存并上架模型。"],
  download:["开始下载","下载完成后，请在导入目录确认模型信息并选择运行环境。"]
};
type Action=keyof typeof options;
const dialog=ref<Action|null>(null);
const target=shallowRef<Artifact>(),candidate=shallowRef<Candidate>();
const filename=ref(""),digest=ref(""),url=ref("");
const name=ref(""),display=ref(""),variant=ref(""),runtime=ref("");
const confirmName=ref("");
const purgeReady=computed(()=>dialog.value!=="purge"||!!target.value?.purgeable&&confirmName.value===target.value.name);
const models=computed(()=>catalog.value?.models??[]);
const compatible=computed(()=>catalog.value?.runtimes.filter(r=>r.automatic)??[]);
const job=computed(()=>catalog.value?.job);
const activeJob=computed(()=>job.value?.state==="running");
const locked=computed(()=>!props.fresh||!props.data.online||!freshCatalog.value||working.value||activeJob.value);
const progress=computed(()=>{
  const data=job.value;
  if(!data||!data.total||data.total<=0||!known(data.received))return null;
  return Math.max(0,Math.min(100,Math.floor(100*data.received/data.total)));
});
const filtered=computed(()=>models.value.filter(m=>{
  const text=[m.display_name,m.variant,m.name,m.runtime].join(" ").toLowerCase();
  return (stage.value==="all"? !m.archived:stageOf(m)===stage.value) && text.includes(search.value.trim().toLowerCase());
}));
const resident=computed(()=>props.data.models.filter(m=>m.state!=="absent"));
const disableHint=computed(()=>{
  if(dialog.value!=="disable")return "";
  if(models.value.filter(m=>m.enabled).length<=1)return "至少保留一个已上架模型，请先上架其他模型。";
  if(resident.value.some(m=>m.name===name.value))return "请先在调度工作台回收该模型实例。";
  return "";
});
const instance=(name:string)=>props.data.models.find(m=>m.name===name);
const modelName=(name:string)=>modelTitle(name,models.value.find(m=>m.name===name)??props.data.labels?.[name]);
let timer:number|undefined,epoch=0;
function stop(){
  epoch++;
  window.clearTimeout(timer);
  reading.value=false;
}
function failure(e:unknown) {
  if(e instanceof ApiError&&e.status===401)emit("expired",e);
  else {
    const message=e instanceof ApiError?e.message:"无法读取模型目录，请刷新后重试。";
    if(dialog.value) formError.value=message;
    else error.value=message;
  }
}
async function readCatalog(scan=false) {
  if(working.value)return;
  stop();
  const id=epoch;
  reading.value=true;
  if(scan){error.value=notice.value="";freshCatalog.value=false}
  try {
    const result=await api<Catalog>("admin/catalog");
    if(id!==epoch)return;
    const finished=activeJob.value&&result.job?.state!=="running";
    catalog.value=result;
    freshCatalog.value=true;
    if(finished)emit("changed");
    if(scan)notice.value="扫描完成，共找到 "+result.imports.length+" 个文件。";
  }catch(e){if(id===epoch){freshCatalog.value=false;failure(e)}}
  finally{
    if(id===epoch){
      reading.value=false;
      if(activeJob.value)timer=window.setTimeout(readCatalog,1500);
    }
  }
}
watch(()=>[props.tab,props.refreshId],()=>{
  stop(); notice.value=error.value="";dialog.value=null;
  if(!props.data.simulation&&props.tab!=="node")void readCatalog();
},{immediate:true});
onUnmounted(stop);
function open(action:CatalogAction,m:Artifact) {
  if(locked.value)return;
  formError.value="";
  target.value=m;
  confirmName.value="";
  name.value=m.name;
  display.value=m.display_name;
  dialog.value=action;
}
function openImport(m:Candidate) {
  if(locked.value||m.error)return;
  formError.value="";
  candidate.value=m;
  name.value=suggestId(m.filename);
  display.value=m.display_name||name.value;
  variant.value=m.variant;
  runtime.value=compatible.value.length===1?compatible.value[0].id:"";
  dialog.value="import";
}
function openDownload(){
  if(locked.value)return;
  url.value=filename.value=digest.value=formError.value="";
  dialog.value="download";
}
function changeLink(next:string){
  if(!filename.value||filename.value===downloadFile(url.value))filename.value=downloadFile(next.trim());
  url.value=next;
}
async function send(path:string,body:object,message:string) {
  if(working.value)return;
  stop();
  const id=epoch;
  working.value=true;
  notice.value=formError.value=error.value="";
  try{
    await api("admin/"+path,body);
    if(id!==epoch)return;
    if(dialog.value==="archive"||dialog.value==="purge")stage.value="archived";
    else if(dialog.value)stage.value="all";
    search.value="";
    dialog.value=null;
    notice.value=message;
    emit("changed");
  }catch(e){if(id===epoch)failure(e)}
  finally{
    if(id===epoch){
      working.value=false;
      freshCatalog.value=false;
      void readCatalog();
    }
  }
}
function save(){
  const action=dialog.value;
  if(!action||locked.value||disableHint.value||!purgeReady.value)return;
  formError.value="";
  if(action==="purge"){
    void send("catalog",{action,name:name.value,confirm_name:confirmName.value,sha256:target.value?.sha256},
      "清理请求已提交，请查看文件校验结果。");
    return;
  }
  if(action==="download"){
    const link=url.value.trim(),file=filename.value.trim(),sha=digest.value.trim().toLowerCase();
    if(!validLink(link)){formError.value="请使用 Hugging Face 或 ModelScope 的 HTTPS 模型直链，请勿填写令牌或临时签名。";return}
    if(!validFile(file)){formError.value="文件名应以字母或数字开头，使用英文字母、数字、点、下划线和短横线，并以 .gguf 结尾。";return}
    if(!validDigest(sha)){formError.value="请填写 64 位十六进制 SHA256。";return}
    void send("download",{url:link,filename:file,sha256:sha},"下载请求已提交。");
    return;
  }
  const display_name=display.value.trim();
  if((action==="edit"||action==="import")&&!validDisplay(display_name)){
    formError.value="模型名称应为 1 至 96 个可打印字符。";return;
  }
  if(action==="import"){
    const id=name.value.trim(),quant=variant.value.trim();
    if(!candidate.value||!runtime.value){formError.value="请选择运行环境。";return}
    if(!validId(id)||!validId(quant)){formError.value="请检查模型标识和量化格式。";return}
    if(models.value.some(m=>m.name===id)){formError.value="此模型标识已存在，请更换标识。";return}
    void send("import",{filename:candidate.value.filename,name:id,variant:quant,runtime:runtime.value,display_name},"导入请求已提交。");
    return;
  }
  void send("catalog",{action,name:name.value,...(action==="edit"?{display_name}:{})},action==="enable"?"上架请求已提交。":options[action][0]+"操作已完成。");
}
</script>
<template>
  <ElAlert v-if="notice" :title="notice" type="success" @close="notice=''"/>
  <ElAlert v-if="error" :title="error" type="error" @close="error=''"/>
  <template v-if="tab==='node'">
    <Overview :data="data" :samples="samples"/>
    <section class="card">
      <div class="row">
        <h2><ElIcon><Cpu/></ElIcon>{{data.simulation?"模拟节点":"本机计算节点"}}</h2>
        <ElButton link type="primary" @click="emit('navigate','home')">管理模型实例 →</ElButton>
      </div>
      <div class="stats node-grid">
        <div><small>绑定 GPU</small><strong>1 张</strong></div>
        <div><small>同时执行推理</small><strong>1 个</strong></div>
        <div><small>每人任务上限</small><strong>{{data.limit}} 个</strong></div>
        <div><small>加载中的实例及驻留实例</small><strong>{{resident.length}} 个</strong></div>
      </div>
      <div v-if="resident.length" class="scroll">
        <table><thead><tr><th>模型</th><th>状态</th><th>显存需求</th><th>并发占用</th></tr></thead>
          <tbody><tr v-for="m in resident" :key="m.name">
            <td>{{modelTitle(m.name,m)}}</td><td><span :class="['badge',m.state]">{{label(m.state)}}</span></td>
            <td>{{gib(m.mib)}} GiB</td><td>{{m.used}} / {{m.slots}}</td>
          </tr></tbody>
        </table>
      </div>
      <p v-else class="empty">{{data.online&&fresh?"当前没有驻留实例。提交推理任务或预热模型后可查看。":"等待节点状态更新。"}}</p>
      <small>多个模型可以同时驻留在显存中。调度器依次执行任务，并在显存不足时尝试回收空闲实例。</small>
    </section>
  </template>
  <div v-else-if="data.simulation" class="card empty">模拟节点不提供真实模型与运行环境管理。</div>
  <template v-else-if="catalog">
    <ElAlert v-if="catalog.error" type="warning" :title="catalog.error" :closable="false"/>
    <section v-if="tab==='runtimes'" class="card">
      <div class="row">
        <h2><ElIcon><Collection/></ElIcon>本机运行环境</h2>
        <ElButton type="primary" @click="emit('navigate','catalog')">前往模型管理</ElButton>
      </div>
      <p class="explain">管理员导入新模型时，可从服务器已验证的环境中选择兼容项。多个模型可共用同一份 llama.cpp，减少磁盘占用。</p>
      <div class="scroll">
        <table><thead><tr><th>环境标识</th><th>文件数</th><th>磁盘占用</th><th>自动显存评估</th><th>关联模型</th><th>引用数</th></tr></thead>
          <tbody><tr v-for="r in catalog.runtimes" :key="r.id">
            <td>{{r.id}}</td><td>{{r.files}}</td><td>{{fileSize(r.size_bytes)}}</td>
            <td><span :class="['badge',r.automatic?'idle':'blocked']">{{r.automatic?"可用":"需检查"}}</span></td>
            <td><div v-for="m in r.models" :key="m">{{modelName(m)}}</div></td>
            <td>{{r.models.length}}</td>
          </tr></tbody>
        </table>
      </div>
      <p v-if="!catalog.runtimes.length" class="empty">暂无运行环境，请联系服务器维护者安装。</p>
    </section>
    <template v-else>
      <section class="card">
        <div class="row">
          <h2><ElIcon><Box/></ElIcon>模型目录</h2>
          <div class="cluster filter">
            <ElInput v-model="search" placeholder="名称、标识或量化" aria-label="搜索模型" :prefix-icon="Search" clearable/>
            <select v-model="stage" aria-label="上架状态">
              <option v-for="(text,id) in stages" :key="id" :value="id">{{id==='all'?'未归档':text}}</option>
            </select>
          </div>
        </div>
        <div v-if="catalog.disk" class="stats node-grid">
          <div><small>登记模型文件</small><strong>{{fileSize(catalog.disk.models_bytes)}}</strong></div>
          <div><small>导入目录可用文件</small><strong>{{fileSize(catalog.disk.imports_bytes)}}</strong></div>
          <div><small>归档候选文件</small><strong>{{fileSize(catalog.disk.reclaimable_bytes)}}</strong></div>
          <div><small>磁盘可用 / 共 {{fileSize(catalog.disk.total_bytes)}}</small><strong>{{fileSize(catalog.disk.free_bytes)}}</strong></div>
        </div>
        <p v-if="stage==='archived'" class="explain">归档保留文件。仅可清理未被其他计划引用且通过完整性校验的专属副本。文件大小为逻辑大小，实际释放空间以磁盘为准。</p>
        <div v-if="job?.kind==='purge'" class="job" role="status">
          <b>清理 {{job.filename}} · {{label(job.state)}}</b>
          <progress v-if="activeJob" :value="progress??undefined" max="100" aria-label="文件校验进度"></progress>
          <p :class="job.state==='failed'?'red':'muted'">{{job.message}}</p>
        </div>
        <div class="scroll compact-models">
          <table>
            <thead><tr><th>模型名称 / 标识</th><th>量化</th><th>文件大小</th><th>运行环境</th><th>显存需求</th><th>状态</th><th>操作</th></tr></thead>
            <tbody><tr v-for="m in filtered" :key="m.name">
              <td class="wrap-cell">{{m.display_name}}<small class="model-sub">{{m.name}}</small></td>
              <td data-title="量化">{{m.variant}}</td><td data-title="文件大小">{{fileSize(m.size_bytes)}}</td><td data-title="运行环境">{{m.runtime}}</td>
              <td data-title="显存需求">{{known(instance(m.name)?.mib)?gib(instance(m.name)?.mib)+" GiB":"—"}}</td>
              <td><span :class="['badge',m.archived?'':m.enabled?'idle':'queued']">{{stages[stageOf(m)]}}</span></td>
              <td>
                <template v-if="m.archived">
                  <template v-if="m.size_bytes">
                    <ElButton link type="primary" :disabled="locked" @click="open('restore',m)">恢复</ElButton>
                    <ElButton v-if="m.purgeable" link type="danger" :disabled="locked" @click="open('purge',m)">清理文件</ElButton>
                  </template>
                  <small v-else>文件已清理或缺失</small>
                </template>
                <template v-else>
                  <ElButton link type="primary" :disabled="locked" @click="open('edit',m)">编辑</ElButton>
                  <ElButton v-if="m.enabled" link type="primary" :disabled="locked" @click="open('disable',m)">下架</ElButton>
                  <template v-else>
                    <ElButton link type="primary" :disabled="locked" @click="open('enable',m)">上架</ElButton>
                    <ElButton link type="danger" :disabled="locked" @click="open('archive',m)">归档</ElButton>
                  </template>
                </template>
              </td>
            </tr></tbody>
          </table>
        </div>
        <p v-if="!filtered.length" class="empty">{{models.length?"当前筛选下没有模型。":"暂无模型。可从下方导入目录添加。"}}</p>
        <div class="row catalog-foot">
          <small>共 {{filtered.length}} 个版本。下架前请先结束相关任务并回收实例。</small>
          <ElButton link type="primary" @click="emit('navigate','home')">前往调度工作台 →</ElButton>
        </div>
      </section>
      <section class="card">
        <div class="row">
          <h2><ElIcon><FolderOpened/></ElIcon>导入目录</h2>
          <div class="cluster">
            <ElButton :icon="Refresh" :loading="reading&&!activeJob" :disabled="working||reading" @click="readCatalog(true)">扫描目录</ElButton>
            <ElButton :icon="Download" type="primary" :disabled="locked" @click="openDownload">链接下载</ElButton>
          </div>
        </div>
        <p class="explain">将单文件 GGUF 放入服务器的 <code>{{catalog.inbox}}</code> 后扫描，或通过链接下载。</p>
        <div v-if="job&&job.kind!=='purge'" class="job" role="status">
          <div class="row">
            <div class="cluster"><b>{{job.kind==="download"?"下载":job.kind==="enable"?"上架":"导入"}}</b><span class="file-name">{{job.filename}}</span>
              <span :class="['badge',job.state]">{{label(job.state)}}</span></div>
            <ElButton v-if="activeJob&&job.kind==='download'" link type="danger" :disabled="working" @click="send('download/cancel',{},'已请求取消下载。')">取消下载</ElButton>
          </div>
          <div v-if="activeJob" class="cluster">
            <progress :value="progress??undefined" max="100" aria-label="任务进度"></progress>
            <small v-if="progress!==null">{{progress}}% · {{fileSize(job.received)}} / {{fileSize(job.total)}}</small>
            <small v-else-if="job.received">{{fileSize(job.received)}}</small>
          </div>
          <p v-if="job.message" :class="job.state==='failed'?'red':'muted'">{{job.message}}</p>
        </div>
        <div v-if="catalog.imports.length" class="scroll compact-imports">
          <table>
            <thead><tr><th>文件</th><th>文件大小</th><th>识别结果</th><th>操作</th></tr></thead>
            <tbody><tr v-for="m in catalog.imports" :key="m.filename">
              <td class="wrap-cell">{{m.filename}}</td><td data-title="文件大小">{{fileSize(m.size_bytes)}}</td>
              <td data-title="识别结果" class="wrap-cell" :class="{red:m.error}">{{m.error||modelTitle("待确认",m)}}</td>
              <td><ElButton link type="primary" :disabled="locked||!!m.error" @click="openImport(m)">导入模型</ElButton></td>
            </tr></tbody>
          </table>
        </div>
        <p v-else-if="!activeJob" class="empty">没有可导入的 GGUF 文件。</p>
      </section>
    </template>
    <ElDialog :model-value="!!dialog" :title="dialog==='download'?'从链接下载 GGUF':dialog==='import'?'登记模型':dialog==='purge'?'永久清理归档模型文件':dialog?options[dialog][0]+'模型':''"
      width="min(92vw,520px)" :close-on-click-modal="false" :close-on-press-escape="!working" :show-close="!working" @close="dialog=null">
      <form v-if="dialog" class="edit" method="post" @submit.prevent="save">
        <template v-if="dialog==='download'">
          <label for="model-url">模型直链</label>
          <ElInput id="model-url" :model-value="url" autocomplete="off" placeholder="https://huggingface.co/…/resolve/main/model.gguf" @update:model-value="changeLink"/>
          <small>支持 Hugging Face、ModelScope 的公开 HTTPS /resolve/ 直链，文件上限 32 GiB。请勿填写私人令牌。</small>
          <label for="model-file">保存文件名</label>
          <ElInput id="model-file" v-model="filename" autocomplete="off" placeholder="model.gguf"/>
          <label for="model-digest">文件 SHA256</label>
          <ElInput id="model-digest" v-model="digest" autocomplete="off" placeholder="从发布方获取 64 位十六进制摘要"/>
        </template>
        <template v-else-if="dialog==='import'">
          <p>{{candidate?.filename}} · {{fileSize(candidate?.size_bytes??null)}}</p>
          <label for="model-id">唯一标识</label><ElInput id="model-id" v-model="name"/>
          <small>以字母或数字开头，可含下划线、短横线和点，最多 48 个字符。登记后不可更改。</small>
          <label for="model-variant">量化版本</label><ElInput id="model-variant" v-model="variant" :readonly="!!candidate?.variant" placeholder="例如 Q4_K_M"/>
          <label for="model-runtime">共享运行环境</label>
          <select id="model-runtime" v-model="runtime">
            <option disabled value="">选择与此模型兼容的环境</option>
            <option v-for="r in compatible" :key="r.id" :value="r.id">{{r.id}} · 已关联 {{r.models.length}} 个模型</option>
          </select>
          <small v-if="!compatible.length" class="red">请先在服务器准备可自动评估显存的运行环境。</small>
        </template>
        <template v-else-if="target">
          <p><b>{{modelName(target.name)}}</b> · {{target.name}}</p>
          <small class="digest">SHA256　{{target.sha256}}</small>
        </template>
        <template v-if="dialog==='import'||dialog==='edit'">
          <label for="display-name">模型名称</label>
          <ElInput id="display-name" v-model="display" placeholder="例如 Qwen3-0.6B"/>
        </template>
        <p>{{options[dialog][1]}}</p>
        <template v-if="dialog==='purge'&&target">
          <p class="red">将永久删除 {{fileSize(target.size_bytes)}} 的模型副本，无法撤销。</p>
          <label for="purge-id">输入模型标识 <b>{{target.name}}</b> 确认</label>
          <ElInput id="purge-id" v-model="confirmName" autocomplete="off" placeholder="完整标识，区分大小写"/>
        </template>
        <p v-if="disableHint" class="red">{{disableHint}}</p>
        <ElAlert v-if="formError" type="error" :title="formError" :closable="false"/>
        <div class="row">
          <ElButton :disabled="working" @click="dialog=null">取消</ElButton>
          <ElButton :type="dialog==='archive'||dialog==='purge'?'danger':'primary'" native-type="submit" :loading="working"
            :disabled="locked||!!disableHint||!purgeReady">{{options[dialog][0]}}</ElButton>
        </div>
      </form>
    </ElDialog>
  </template>
  <div v-else-if="!error" class="empty">正在读取本机资源…</div>
</template>
