<script setup lang="ts">
import {computed,ref,shallowRef,onUnmounted,watch} from "vue";
import {ElAlert,ElButton,ElDialog,ElIcon} from "element-plus";
import {Cpu,Download,Histogram,Timer,Tickets,TrendCharts} from "@element-plus/icons-vue";
import {api,ApiError} from "./api";
import {date,gib,known,label,modelTitle,number,policies,reusePercent,time,type Status} from "./domain";
import {chartPaths,intervals,sinceTime,type Analytics,type TaskPage} from "./admin";
import PolicyComparison from "./PolicyComparison.vue";
import DecisionLog from "./DecisionLog.vue";

const props=defineProps<{tab:"tasks"|"analytics"; data:Status;refreshId:number}>();
const emit=defineEmits<{expired:[error:ApiError]}>();
const interval=ref<keyof typeof intervals>("all"),custom=ref("");
const state=ref("all"),page=ref(0),limit=20;
const filters={all:"全部状态",active:"进行中",running:"执行中",queued:"排队中",finished:"已结束",succeeded:"已完成",cancelled:"已取消",failed:"失败",expired:"已超时",interrupted:"已中断"};
const error=ref(""),loading=ref(false),pageData=shallowRef<TaskPage>(),report=shallowRef<Analytics>();
const loaded=ref(""),querySince=ref("");
const selected=ref("");
const task=computed(()=>pageData.value?.items.find(t=>t.id===selected.value));
const exportUrl=computed(()=>"/api/admin/analytics.csv"+(querySince.value?"?since="+encodeURIComponent(querySince.value):""));
const waitMax=computed(()=>Math.max(1,...(report.value?.policies.map(m=>m.avg_wait_ms??0)??[])));
const points=computed(()=>chartPaths(report.value?.samples??[]));
const line=computed(()=>points.value.map(p=>p.x+","+p.y).join(" "));
const modelName=(id:string)=>modelTitle(id,props.data.labels?.[id]);
function throughput(rate:number|null){
  if(!known(rate))return "—";
  return rate>0&&rate<.001?"<0.001":rate.toFixed(3);
}
let generation=0;
function invalidate(){
  generation++;
  loading.value=false;
}
async function update(reset=false){
  if(loading.value&&!reset)return;
  const id=++generation;
  if(reset){
    selected.value="";
    pageData.value=undefined;
    report.value=undefined;
    loaded.value="";
  }
  const since=sinceTime(interval.value,custom.value);
  if(since===null){
    loading.value=false;
    error.value="请选择不晚于当前时间的起始时刻。";
    return;
  }
  const params=new URLSearchParams();
  if(since)params.set("since",since);
  loading.value=true;
  error.value="";
  try{
    if(props.tab==="tasks"){
      params.set("state",state.value);
      params.set("limit",String(limit));
      params.set("offset",String(page.value*limit));
      const tasks=await api<TaskPage>("admin/tasks?"+params);
      if(id!==generation)return;
      if(!tasks.items.length&&page.value>0){
        page.value=Math.max(0,Math.ceil(tasks.total/limit)-1);
        return;
      }
      pageData.value=tasks;
    }else{
      const result=await api<Analytics>("admin/analytics"+(since?"?"+params:""));
      if(id!==generation)return;
      report.value=result;
    }
    querySince.value=since;
    loaded.value=new Date().toLocaleTimeString("zh-CN",{hour12:false});
  }catch(e){
    if(id!==generation)return;
    if(e instanceof ApiError&&e.status===401)emit("expired",e);
    else error.value=(e instanceof ApiError?e.message:"查询失败，请刷新。")+(loaded.value?" 当前显示上次结果。":"");
  }
  finally{if(id===generation)loading.value=false}
}
watch(()=>[props.tab,state.value,interval.value,custom.value],()=>{
  if(page.value)page.value=0;
  else void update(true);
},{immediate:true});
watch(page,()=>void update(true));
watch(()=>props.refreshId,()=>void update(true));
// Follow the authenticated status poll for the live queue. Historical aggregates are fetched on demand.
watch(()=>props.data,()=>{if(props.tab==="tasks")void update()});
onUnmounted(invalidate);
</script>
<template>
  <div class="row report-toolbar">
    <div class="cluster">
      <select v-if="tab==='tasks'" v-model="state" aria-label="任务状态">
        <option v-for="(title,id) in filters" :key="id" :value="id">{{title}}</option>
      </select>
      <label class="field">提交时间
        <select v-model="interval" aria-label="统计时段">
          <option v-for="(title,id) in intervals" :key="id" :value="id">{{title}}</option>
        </select>
      </label>
      <input v-if="interval==='custom'" type="datetime-local" v-model="custom" aria-label="本地起始时间"/>
    </div>
    <small v-if="tab==='tasks'">{{loaded?loaded+" 更新 · ":""}}自动刷新</small>
    <a v-else-if="report" class="download" :href="exportUrl" download><ElIcon><Download/></ElIcon>导出全局指标 CSV</a>
  </div>
  <ElAlert v-if="error" :title="error" type="error" :closable="false"/>
  <section v-if="tab==='tasks'&&pageData" class="card">
    <div class="row">
      <h2><ElIcon><Tickets/></ElIcon>全局任务 <small>共 {{number(pageData.total)}} 条</small></h2>
      <div class="cluster">
        <small>当前节点</small>
        <span class="badge running">执行中 {{data.running}}</span>
        <span class="badge queued">排队中 {{data.queued}}</span>
      </div>
    </div>
    <p class="explain">进行中的任务优先显示。仅展示调度指标，问题和回答对提交者本人可见。</p>
    <div class="scroll">
      <table>
        <thead><tr><th>提交时间</th><th>用户</th><th>模型 / 操作</th><th>状态</th><th>策略</th><th>复用</th><th>排队</th><th>加载</th><th>生成</th><th>总耗时</th><th>操作</th></tr></thead>
        <tbody><tr v-for="t in pageData.items" :key="t.id">
          <td>{{date(t.created_at)}}</td><td>{{t.user}}</td>
          <td class="wrap-cell">{{modelName(t.model)}}<span class="model-sub">{{label(t.kind)}}</span></td>
          <td><span :class="['badge',t.state]">{{label(t.state)}}</span></td>
          <td>{{policies[t.policy]?.[0]}}</td><td>{{t.warm==null?"—":t.warm?"是":"否"}}</td>
          <td>{{time(t.wait_ms)}}</td><td>{{time(t.load_ms)}}</td><td>{{time(t.generation_ms)}}</td><td>{{time(t.total_ms)}}</td>
          <td><ElButton link type="primary" @click="selected=t.id">决策</ElButton></td>
        </tr></tbody>
      </table>
    </div>
    <p v-if="!pageData.items.length" class="empty">当前筛选下暂无任务。</p>
    <ElDialog :model-value="!!selected" title="调度时间线" width="min(92vw, 720px)" @close="selected=''">
      <template v-if="task">
        <div class="cluster"><strong>{{modelName(task.model)}}</strong>{{policies[task.policy]?.[0]}}
          <span :class="['badge',task.state]">{{label(task.state)}}</span></div>
        <p class="explain">{{task.user}} · {{date(task.created_at)}} 提交 · 以下时间从提交时开始计算</p>
        <DecisionLog :events="task.events"/>
      </template>
      <p v-else>该任务已移出当前列表，请在全部状态中查询。</p>
    </ElDialog>
    <div class="row pager"><small>时间按本机时区显示，空缺指标显示为「—」。</small>
      <div class="cluster">
        <ElButton size="small" :disabled="!page||loading" @click="page--">上一页</ElButton>
        {{page+1}} / {{Math.max(1,Math.ceil(pageData.total/limit))}}
        <ElButton size="small" :disabled="(page+1)*limit>=pageData.total||loading" @click="page++">下一页</ElButton>
      </div>
    </div>
  </section>
  <template v-else-if="tab==='analytics'&&report">
    <section class="card">
      <div class="row">
        <h2><ElIcon><Histogram/></ElIcon>全局推理概览</h2>
        <small>截至 {{date(report.as_of)}} · 点击右上角刷新统计</small>
      </div>
      <div class="stats report-stats">
        <div><small>已完成 / 已提交</small><strong>{{number(report.summary.completed)}} / {{number(report.summary.submitted)}}</strong></div>
        <div><small>平均排队</small><strong>{{time(report.summary.avg_wait_ms)}}</strong></div>
        <div><small>平均总耗时</small><strong>{{time(report.summary.avg_total_ms)}}</strong></div>
        <div><small>吞吐量（请求 / 秒）</small><strong>{{throughput(report.summary.throughput_rps)}}</strong></div>
      </div>
      <div class="summary-line">
        <span>推理用户 <b>{{number(report.summary.users)}}</b></span>
        <span>平均生成 <b>{{time(report.summary.avg_generation_ms)}}</b></span>
        <span>输入 Token <b>{{number(report.summary.input_tokens)}}</b></span>
        <span>输出 Token <b>{{number(report.summary.output_tokens)}}</b></span>
      </div>
      <p class="explain">吞吐量按成功推理次数除以首个成功请求提交至末个成功请求完成之间的秒数计算。CSV 最多导出 50,000 条任务，包含用户与指标，省略问答正文。</p>
    </section>
    <div class="columns analytics-plots">
      <section class="card">
        <div class="row"><h2><ElIcon><Timer/></ElIcon>策略平均排队时间</h2><small>越短越好</small></div>
        <div class="bars" v-if="report.policies.some(m=>known(m.avg_wait_ms))">
          <div v-for="row in report.policies" :key="row.policy" class="bar-line">
            <span>{{policies[row.policy]?.[0]}}</span>
            <div><i v-if="known(row.avg_wait_ms)" :class="row.policy" :style="{width:row.avg_wait_ms/waitMax*100+'%'}"></i></div>
            <b>{{time(row.avg_wait_ms)}}</b>
          </div>
        </div>
        <p v-else class="empty">完成推理后可查看各策略的排队时间。</p>
      </section>
      <section class="card">
        <div class="row">
          <h2><ElIcon><TrendCharts/></ElIcon>显存占用率</h2>
          <small>峰值 {{known(report.peak_mib)?gib(report.peak_mib)+" GiB":"—"}}</small>
        </div>
        <div class="plot" v-if="points.length">
          <svg viewBox="0 0 600 100" role="img" aria-label="显存占用率分段峰值，纵轴从 0% 到 100%" preserveAspectRatio="none">
            <path d="M0 1H600M0 50H600M0 100H600" stroke="#d5e8e3" stroke-dasharray="4 4"/>
            <polygon :points="'0,100 '+line+' 600,100'" v-if="points.length>1" fill="#d4f4e7" opacity=".8"/>
            <polyline :points="line" stroke="#078368" stroke-width="2" fill="none" vector-effect="non-scaling-stroke"/>
            <circle :cx="points.at(-1)!.x" :cy="points.at(-1)!.y" r="3" fill="#078368"/>
          </svg>
          <div class="row"><small>{{date(report.samples[0].at)}}</small><small>{{date(report.samples.at(-1)!.at)}}</small></div>
        </div>
        <p v-else class="empty">该时段暂无显存样本。</p>
        <small>选定时段内最近 24 小时的显存采样，按分段峰值展示。</small>
      </section>
    </div>
    <PolicyComparison :rows="report.policies" global/>
    <section class="card">
      <div class="row"><h2><ElIcon><Cpu/></ElIcon>按模型统计</h2><small>包括预热和回收操作</small></div>
      <div class="scroll">
        <table>
          <thead><tr><th>模型</th><th>完成推理</th><th>实例复用率</th><th>平均加载</th><th>冷加载</th><th>预热</th><th>手动回收</th><th>自动回收</th></tr></thead>
          <tbody><tr v-for="m in report.models" :key="m.model">
            <td>{{modelName(m.model)}}</td><td>{{number(m.completed)}}</td>
            <td>{{reusePercent(m)===null?"—":reusePercent(m)+"%"}}</td>
            <td>{{time(m.avg_load_ms)}}</td>
            <td>{{number(m.loads)}}</td><td>{{number(m.prewarms)}}</td><td>{{number(m.unloads)}}</td><td>{{number(m.evictions)}}</td>
          </tr></tbody>
        </table>
      </div>
      <p v-if="!report.models.length" class="empty">所选时段暂无模型记录。</p>
      <p class="explain">冷加载统计成功推理中新加载的次数。预热和回收分别按成功操作计数，自动回收计入被回收的模型。</p>
    </section>
  </template>
  <div v-else-if="loading" class="empty">正在读取统计数据…</div>
</template>
