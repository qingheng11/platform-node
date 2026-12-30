<script setup lang="ts">
import {computed, onUnmounted, ref, watch} from "vue";
import {ElAlert, ElButton, ElIcon} from "element-plus";
import {Cpu, Timer} from "@element-plus/icons-vue";
import {api, ApiError} from "./api";
import {number, policies, settingsError, type Settings, type Status} from "./domain";

const props=defineProps<{data:Status; fresh:boolean; refreshId:number}>();
const emit=defineEmits<{expired:[error:ApiError]; changed:[]; home:[]}>();
const saved=ref<Settings>();
const draft=ref<Settings>();
const working=ref(false), error=ref(""), notice=ref("");
const invalid=computed(()=>draft.value?settingsError(draft.value,props.data.gpu):"");
const dirty=computed(()=>JSON.stringify(saved.value)!==JSON.stringify(draft.value));
const lockReason=computed(()=>{
  if(!props.fresh||!props.data.online)return "请等节点恢复在线后再保存。";
  if(props.data.queued||props.data.running)return "当前有任务正在排队或执行，请等全部任务结束后再保存。";
  return "";
});
let generation=0;
async function sync(save=false){
  if(working.value)return;
  if(save&&(!dirty.value||invalid.value||lockReason.value||!draft.value))return;
  const id=++generation;
  working.value=true;
  error.value=notice.value="";
  try{
    const result=await api<Settings>("admin/settings",save?draft.value:undefined);
    if(id!==generation)return;
    saved.value=result;
    draft.value={...result};
    if(save){
      notice.value="调度设置已保存。";
      emit("changed");
    }
  }catch(e){
    if(id!==generation)return;
    if(e instanceof ApiError&&e.status===401)emit("expired",e);
    else error.value=e instanceof ApiError?e.message:"调度设置读取失败，请重试。";
  }finally{if(id===generation)working.value=false}
}
watch(()=>props.refreshId,()=>{
  if(!dirty.value)void sync();
  else notice.value="保留了未保存的修改。如需获取服务器上的值，请点击重新读取。";
},{immediate:true});
onUnmounted(()=>generation++);
</script>
<template>
  <ElAlert v-if="error" type="error" :title="error" :closable="false"/>
  <ElAlert v-if="notice" :type="dirty?'info':'success'" :title="notice" :closable="false"/>
  <form v-if="draft" method="post" class="settings-form" @submit.prevent="sync(true)" @input="notice=error=''">
    <section class="card">
      <div class="row"><h2><ElIcon><Timer/></ElIcon>队列与回收</h2>
        <ElButton link type="primary" @click="emit('home')">工作台切换策略 →</ElButton>
      </div>
      <p class="explain">当前策略为{{policies[data.policy][0]}}。这些参数对所有用户生效。</p>
      <div class="parameters">
        <label>排队超时（秒）<input id="setting-timeout" v-model.number="draft.timeout_s" type="number" min="10" max="1800" required :disabled="working">
          <small>10 到 1,800 秒，超时仍在等待的任务会退出队列。</small></label>
        <label>等待保护（秒）<input id="setting-protection" v-model.number="draft.max_wait" type="number" min="0" :max="draft.timeout_s-1" required :disabled="working">
          <small>达到阈值后优先处理最早的请求。填 0 立即保护，先来先服务始终按到达顺序。</small></label>
        <label>空闲回收（秒）<input id="setting-idle" v-model.number="draft.idle_s" type="number" min="10" max="600" required :disabled="working">
          <small>10 到 600 秒，实例持续空闲后自动释放显存。</small></label>
      </div>
    </section>
    <section class="card">
      <div class="row"><h2><ElIcon><Cpu/></ElIcon>显存管理</h2><small>1 GiB = 1,024 MiB</small></div>
      <p class="explain">真实显卡容量保持不变。降低实验预算，可以在单卡上观察模型争用、实例回收与重新加载。</p>
      <div class="parameters">
        <label>预留显存（MiB）<input id="setting-reserve" v-model.number="draft.reserve_mib" type="number" min="0" max="8192" required :disabled="working">
          <small>0 到 8,192 MiB。调度器会为系统和其他程序保留这部分显存。</small></label>
        <label>实验预算（MiB）<input id="setting-budget" v-model.number="draft.budget_mib" type="number" min="0" :max="data.gpu.total_mib??undefined" required :disabled="working">
          <small>限制所有驻留模型的显存估算总量。至少 256 MiB，填 0 关闭额外限制。</small></label>
        <div class="capacity">
          <span>显卡总量 <b>{{number(data.gpu.total_mib)}} MiB</b></span>
          <span>驻留模型估算 <b>{{number(data.gpu.charged_mib)}} MiB</b></span>
          <span>当前实验预算 <b>{{saved?.budget_mib?number(saved.budget_mib)+" MiB":"不限"}}</b></span>
        </div>
      </div>
    </section>
    <div class="row">
      <small :class="{red:invalid}">{{invalid||lockReason||(dirty?"参数已修改，保存后生效。":"仅在队列为空、没有运行任务时可保存。")}}</small>
      <div class="cluster">
        <ElButton :disabled="working" @click="sync()">重新读取</ElButton>
        <ElButton native-type="submit" type="primary" :loading="working" :disabled="!!invalid||!!lockReason||!dirty">保存设置</ElButton>
      </div>
    </div>
  </form>
  <div v-else-if="working" class="empty">正在读取调度参数…</div>
  <div v-else><ElButton @click="sync()">重新读取</ElButton></div>
</template>
<style scoped>
.settings-form{display:grid;gap:18px;grid-template-columns:minmax(0,1fr)}
.parameters{display:grid;gap:20px;grid-template-columns:repeat(3,minmax(0,1fr));margin-top:22px}
label,.capacity{display:grid;align-content:start;font-weight:600;gap:8px}
input{padding:9px 12px;background:#fff;border-radius:8px;border:1px solid var(--el-border-color);width:100%;font-weight:400}
input:focus-visible{outline:3px solid #7dd2b7;outline-offset:2px}
.capacity{background:#eff7f4;border-radius:9px;padding:16px 18px;font-weight:400;color:var(--sub);font-size:13px}
.capacity span{display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px}
.capacity b{color:#075e50}
@media(max-width:1060px){.parameters{grid-template-columns:minmax(0,1fr)}}
</style>
