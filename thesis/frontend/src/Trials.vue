<script setup lang="ts">
import {computed, onUnmounted, ref, watch} from "vue";
import {ElAlert, ElIcon} from "element-plus";
import {Cpu, Histogram, Timer, DataLine} from "@element-plus/icons-vue";
import {api, ApiError} from "./api";
import {date, known, number, policies, time, type Policy} from "./domain";

interface TrialRow {
  policy:Policy; tasks:number; succeeded:number; warm:number; cold:number; evictions:number;
  mean_wait_ms:number|null; p95_wait_ms:number|null; mean_total_ms:number|null; p95_total_ms:number|null;
  mean_load_ms:number|null; throughput_rps:number|null; peak_used_mib:number|null;
}
interface Trial {
  schema:1; source:"measurement"; gpu:string; total_mib:number; budget_mib:number; rounds:number;
  started_utc:string; finished_utc:string; models:string[]; load_pattern:string[]; policies:TrialRow[];
  model_labels?:Record<string,string>;
  batches?:Array<{policy:Policy;round:number;sequence:string[];evictions:number;elapsed_ms:number}>;
}
const props=defineProps<{refreshId:number}>();
const emit=defineEmits<{expired:[error:ApiError]}>();
const trial=ref<Trial>(),loading=ref(false),error=ref("");
const measures={mean_wait_ms:"平均排队",p95_wait_ms:"P95 排队",mean_total_ms:"平均总耗时",p95_total_ms:"P95 总耗时"};
const measure=ref<keyof typeof measures>("mean_wait_ms"), round=ref(1);
const max=computed(()=>Math.max(1,...(trial.value?.policies.map(r=>r[measure.value]??0)??[])));
const rate=(n:number|null)=>known(n)?(n>0&&n<.001?"<0.001":n.toFixed(3)):"—";
const ratio=(r:TrialRow)=>r.warm+r.cold?(100*r.warm/(r.warm+r.cold)).toFixed(1)+"%":"—";
let generation=0;
watch(()=>props.refreshId,async()=>{
  const id=++generation;
  loading.value=true;error.value="";trial.value=undefined;
  try{
    const data=await api<Trial>("admin/trials");
    if(id!==generation||!data||!Object.keys(data).length)return;
    if(data.source!=="measurement"||data.schema!==1||!Array.isArray(data.load_pattern)||
      !Array.isArray(data.policies)||!data.policies.length||!data.policies.every(r=>Object.hasOwn(policies,r.policy)))
      throw new Error();
    round.value=1;
    trial.value=data;
  }catch(e){
    if(id!==generation)return;
    if(e instanceof ApiError&&e.status===401)emit("expired",e);
    else error.value=e instanceof ApiError?e.message:"无法读取对照实验报告，请检查数据格式。";
  }finally{if(id===generation)loading.value=false}
},{immediate:true});
onUnmounted(()=>generation++);
</script>
<template>
  <ElAlert v-if="error" type="error" :title="error" :closable="false"/>
  <p v-else-if="loading" class="empty">正在读取对照实验结果…</p>
  <section v-else-if="!trial" class="card">
    <h2><ElIcon><DataLine/></ElIcon>单卡调度对照实验</h2>
    <p class="empty">暂无已发布的实测结果。请在服务器运行独立对照实验并发布报告，再点击刷新。</p>
  </section>
  <template v-else>
    <section class="card">
      <div class="row"><h2><ElIcon><Cpu/></ElIcon>单卡调度对照实验</h2>
        <small>最近一次实测 · {{date(trial.started_utc)}} 至 {{date(trial.finished_utc)}}</small>
      </div>
      <div class="summary-line trial-meta">
        <span>GPU <b>{{trial.gpu}}</b></span>
        <span>总显存 <b>{{number(trial.total_mib)}} MiB</b></span>
        <span>实验预算 <b>{{trial.budget_mib?number(trial.budget_mib)+" MiB":"不限"}}</b></span>
        <span>每种策略 <b>{{trial.rounds}} 轮</b></span>
      </div>
      <div class="cluster pattern">请求顺序
        <span v-for="(name,i) in trial.load_pattern" :key="i">{{name}}</span>
      </div>
      <div v-if="trial.model_labels&&Object.keys(trial.model_labels).length" class="summary-line model-map">
        <span v-for="(name,code) in trial.model_labels" :key="code">{{code}} <b>{{name}}</b></span>
      </div>
      <p class="explain">固定测试请求在真实 GPU 上运行，每轮各策略从无驻留实例开始，轮换执行顺序。实验独立于工作台的日常任务。</p>
    </section>
    <div class="columns">
      <section class="card">
        <div class="row"><h2><ElIcon><Timer/></ElIcon>耗时对比</h2>
          <select v-model="measure" aria-label="对照指标">
            <option v-for="(title,key) in measures" :key="key" :value="key">{{title}}</option>
          </select>
        </div>
        <div class="bars">
          <div v-for="r in trial.policies" :key="r.policy" class="bar-line">
            <span>{{policies[r.policy][0]}}</span>
            <div><i v-if="known(r[measure])" :class="r.policy" :style="{width:100*(r[measure]??0)/max+'%'}"></i></div>
            <b>{{time(r[measure])}}</b>
          </div>
        </div>
      </section>
      <section class="card">
        <h2><ElIcon><Histogram/></ElIcon>模型加载与回收</h2>
        <div class="scroll comparison-scroll">
          <table>
            <thead><tr><th>策略</th><th>复用率</th><th>复用</th><th>冷加载</th><th>回收</th><th>采样峰值（MiB）</th></tr></thead>
            <tbody><tr v-for="r in trial.policies" :key="r.policy">
              <td>{{policies[r.policy][0]}}</td><td data-title="复用率">{{ratio(r)}}</td><td data-title="复用">{{number(r.warm)}}</td>
              <td data-title="冷加载">{{number(r.cold)}}</td><td data-title="回收">{{number(r.evictions)}}</td><td data-title="采样峰值（MiB）">{{number(r.peak_used_mib)}}</td>
            </tr></tbody>
          </table>
        </div>
        <p class="explain">实验预算限制驻留模型的估算总量。峰值为整张显卡采样到的最大已用显存。</p>
      </section>
    </div>
    <section class="card">
      <h2><ElIcon><DataLine/></ElIcon>性能指标</h2>
      <div class="scroll comparison-scroll">
        <table>
          <thead><tr><th>策略</th><th>成功 / 提交</th><th>平均排队</th><th>P95 排队</th><th>平均加载</th><th>平均总耗时</th><th>P95 总耗时</th><th>吞吐量（请求 / 秒）</th></tr></thead>
          <tbody><tr v-for="r in trial.policies" :key="r.policy">
            <td>{{policies[r.policy][0]}}</td><td data-title="成功 / 提交">{{number(r.succeeded)}} / {{number(r.tasks)}}</td><td data-title="平均排队">{{time(r.mean_wait_ms)}}</td>
            <td data-title="P95 排队">{{time(r.p95_wait_ms)}}</td><td data-title="平均加载">{{time(r.mean_load_ms)}}</td><td data-title="平均总耗时">{{time(r.mean_total_ms)}}</td>
            <td data-title="P95 总耗时">{{time(r.p95_total_ms)}}</td><td data-title="吞吐量（请求 / 秒）">{{rate(r.throughput_rps)}}</td>
          </tr></tbody>
        </table>
      </div>
      <p class="explain">耗时仅统计成功请求。平均加载采用节点计时，复用计为零。P95 取耗时升序排列后第 ⌈0.95 × 样本数⌉ 项。吞吐量为成功请求数除以各批次执行秒数之和。</p>
    </section>
    <section v-if="trial.batches?.length" class="card">
      <div class="row">
        <h2><ElIcon><Timer/></ElIcon>实际派发顺序</h2>
        <select v-model.number="round" aria-label="实验轮次">
          <option v-for="n in trial.rounds" :value="n" :key="n">第 {{n}} 轮</option>
        </select>
      </div>
      <div class="sequence" v-for="b in trial.batches.filter(item=>item.round===round)" :key="b.policy">
        <b>{{policies[b.policy][0]}}</b>
        <div class="cluster pattern"><span v-for="(code,i) in b.sequence" :key="i" :class="{second:code==='M2'}">{{code}}</span></div>
        <small>回收 {{b.evictions}} 次 · 整批 {{time(b.elapsed_ms)}}</small>
      </div>
      <p class="explain">按各策略在这一轮的测试先后排列。每行从首个请求提交计时，到最后一个请求结束。不含校准和批次间清场。</p>
    </section>
  </template>
</template>
<style scoped>
.trial-meta{margin:17px 0}
.model-map{margin-top:10px;overflow-wrap:anywhere}
.pattern{gap:8px;font-size:13px;color:var(--sub)}
.pattern span{display:flex;align-items:center;gap:8px;color:#006850;background:#e6f7f1;border-radius:6px;padding:4px 9px;font-weight:600;overflow-wrap:anywhere}
.pattern span+span:before{content:"→";color:#52877d}
.sequence{display:flex;gap:14px;align-items:center;flex-wrap:wrap;margin:16px 0}
.sequence>b{min-width:92px}
.sequence small{margin-left:auto}
.pattern span.second{background:#e8f0ff;color:#275399}
.pattern{flex-wrap:wrap}
select{padding:5px 10px}
@media(max-width:660px){
  .comparison-scroll{max-height:none;overflow:visible}
  thead{display:none}
  tr{display:grid;grid-template-columns:repeat(2,minmax(0,1fr));align-items:center;gap:9px;padding:12px 0;border-top:1px solid var(--edge)}
  td,td:last-child{padding:0;border:0;white-space:normal;text-align:left}
  td:first-child{color:#006b54}
  td[data-title]:before{display:block;content:attr(data-title);color:var(--sub);font-size:11px}
}
</style>
