<script setup lang="ts">
import { computed, onMounted, onUnmounted, ref, shallowRef } from "vue";
import { ElAlert, ElButton, ElDialog, ElIcon, ElInput, ElSwitch } from "element-plus";
import { Clock, Cpu, DataAnalysis, Document, Download, Expand, Grid, Histogram, Key,
  Box, Collection, Monitor, Tickets, TrendCharts, Operation, DataLine,
  Position, Refresh, SwitchButton, User, UserFilled } from "@element-plus/icons-vue";
import { api, ApiError } from "./api";
import { byteLength, canCancel, canUnload, date, gib, label, lanHttp, number, pending, policies, time, validPassword,
  sampleMemory, activeModels, modelOptions, modelTitle, budgetBlocked, remaining, validDailyLimit, type Sample, type Labels,
  validPrompt, validUser, type Audit, type Model, type Policy, type Session, type Status, type Task, type User as Account } from "./domain";
import Overview from "./Overview.vue";
import TaskDetail from "./TaskDetail.vue";
import PolicyComparison from "./PolicyComparison.vue";
import Resources from "./Resources.vue";
import Scheduling from "./Scheduling.vue";
import SchedulerSettings from "./SchedulerSettings.vue";
import Trials from "./Trials.vue";

const tabs = {
  home: { name: "调度工作台", icon: Grid }, history: { name: "任务记录", icon: Clock },
  stats: { name: "个人用量", icon: DataAnalysis },
  catalog: { name: "模型管理", icon: Box }, runtimes: { name: "运行环境", icon: Collection },
  node: { name: "计算节点", icon: Monitor }, tasks: { name: "全局任务", icon: Tickets },
  settings: {name:"调度设置",icon:Operation}, analytics: { name: "运行统计", icon: TrendCharts },
  trials: {name:"对照实验",icon:DataLine}, users: { name: "用户管理", icon: User },
  audit: { name: "操作日志", icon: Document }
};
type Tab = keyof typeof tabs;
const sections: Partial<Record<Tab,string>>={home:"工作空间",catalog:"资源管理",tasks:"调度管理",users:"系统管理"};
const publicTab=(key:Tab)=>["home","history","stats"].includes(key);
const refreshId=ref(0);
type AdminMode = "create" | "reset" | "role" | "access" | "quota";
const blank: Session = {user:null, admin:false, must_change:false};
const session = ref<Session>(blank);
const data = shallowRef<Status>();
const isLanHttp = lanHttp(window.location.protocol, window.location.hostname);
const samples = shallowRef<Sample[]>([]);
const tab = ref<Tab>("home");
const page = ref(0), total = ref(0), pageSize = 20;
const history = shallowRef<Task[]>([]), users = shallowRef<Account[]>([]), audit = shallowRef<Audit[]>([]);
const historyLabels=shallowRef<Labels>({});
const detailLabels=computed(()=>({...historyLabels.value,...data.value?.labels}));
const modalTask = ref<string | null>(null);
const detail = computed(() => data.value?.tasks.find(t=>t.id===modalTask.value) ?? history.value.find(t=>t.id===modalTask.value));
const forcePassword = computed(() => !!session.value.user && session.value.must_change);
const changing = ref(false);
const authOnly = computed(() => !session.value.user || forcePassword.value || changing.value);
const booting = ref(true), user = ref(""), password = ref(""), nextPassword = ref(""), confirm = ref("");
const prompt = ref(""), model = ref(""), policy = ref<Policy>("cost"), sidebar = ref(false);
const available = computed(()=>modelOptions(activeModels(data.value?.models??[])));
const restricted=(m:Model)=>budgetBlocked(m,data.value?.gpu.budget_mib);
const selectable= (m:Model)=>!restricted(m)&&m.state!=="blocked";
const chosen=computed(()=>available.value.find(m=>m.name===model.value));
const pendingCount = computed(() => data.value?.tasks.filter(pending).length ?? 0);
const quotaLeft=computed(()=>remaining(data.value?.quota));
const dailyLimit=ref(0);
const currentTask = computed(() => data.value?.tasks.find(pending) ?? data.value?.tasks[0]);
const error = ref(""), warning = ref(""), notice = ref(""), stamp = ref(""), modalError = ref("");
const working = ref(false), polling = ref(false), loading = ref(false), fresh = ref(false);
const canSubmit = computed(() => !!data.value?.online && fresh.value && !working.value &&
  quotaLeft.value!==0 && pendingCount.value < data.value.limit && !!model.value && validPrompt(prompt.value) &&
  !!chosen.value&&selectable(chosen.value));
const policyLock = computed(() => !fresh.value || !!data.value?.queued || !!data.value?.running || !!pendingCount.value || working.value);
const activeUser = ref<Account | null>(null), action = ref<AdminMode|null>(null);
const newName = ref(""), tempPassword = ref(""), newAdmin = ref(false);
const adminTitle = computed(() => {
  if (action.value==="quota") return "设置每日推理额度";
  if (action.value==="create") return "新建用户";
  if (action.value==="reset") return "重置密码";
  if (action.value==="role") return activeUser.value?.admin ? "移除管理员权限" : "授予管理员权限";
  return activeUser.value?.enabled ? "停用账号" : "启用账号";
});
const person = computed(() => newName.value.trim());
let timer: number | undefined, generation = 0, readId = 0;
function clearPasswords() { password.value = nextPassword.value = confirm.value = tempPassword.value = ""; }
function closeDialog() { action.value=null; activeUser.value=null; modalError.value=tempPassword.value=newName.value=""; newAdmin.value=false; }
function stop() {
  generation++; readId++; window.clearTimeout(timer);
  polling.value=loading.value=working.value=false;
}
function reset(s: Session) {
  samples.value=[];historyLabels.value={};
  stop(); session.value=s; data.value=undefined; fresh.value=false; tab.value="home"; page.value=total.value=0;
  changing.value=sidebar.value=false; modalTask.value=null; history.value=[];users.value=[];audit.value=[];
  error.value=warning.value=notice.value=stamp.value=prompt.value=model.value="";
  clearPasswords();closeDialog();
  if (s.user) user.value=s.user;
  if (!authOnly.value) void poll();
}
function fail(e: unknown, modal=false) {
  if (e instanceof ApiError && e.status===401 && session.value.user && !authOnly.value) {
    reset(blank);error.value="会话已失效，请重新登录。";return;
  }
  const message=e instanceof ApiError?e.message:"服务响应异常，请刷新重试。";
  if(modal) modalError.value=message;
  else error.value=message;
}
async function poll() {
  if (authOnly.value || polling.value || working.value) return;
  const gen=generation;
  polling.value=true;window.clearTimeout(timer);
  try {
    const snapshot=await api<Status>("status");
    if(gen!==generation)return;
    if(snapshot.user!==session.value.user||snapshot.admin!==session.value.admin) {
      reset(blank);error.value="当前会话已变更，请重新登录。";return;
    }
    if(!snapshot.gpu||!snapshot.stats||!Array.isArray(snapshot.models)||!Array.isArray(snapshot.tasks))throw new Error();
    const previous=data.value;
    const sameCard=previous?.gpu.name===snapshot.gpu.name&&previous?.gpu.total_mib===snapshot.gpu.total_mib;
    samples.value=snapshot.online?sampleMemory(sameCard?samples.value:[],snapshot.gpu,Date.now()):[];
    if(snapshot.policy!==previous?.policy)policy.value=snapshot.policy;
    const options=activeModels(snapshot.models);
    if(!options.some(m=>m.name===model.value)) {
      // Never submit an existing draft to a silently substituted model.
      if(model.value && prompt.value.trim()) {
        model.value="";
        error.value="原模型已下架，请重新选择模型。";
      }else if(!prompt.value.trim()) model.value=(options.find(m=>m.state!=="blocked"&&
        !budgetBlocked(m,snapshot.gpu.budget_mib))??options[0])?.name??"";
    }
    data.value=snapshot;fresh.value=true;warning.value="";
    stamp.value=new Date().toLocaleTimeString("zh-CN",{hour12:false});
    if(tab.value==="history" && previous && !loading.value &&
      (snapshot.tasks[0]?.id!==previous.tasks[0]?.id||snapshot.tasks[0]?.state!==previous.tasks[0]?.state))void loadTab();
  } catch(e) {
    if(gen!==generation)return;
    samples.value=[];
    fresh.value=false;
    if(e instanceof ApiError&&e.status===401)fail(e);
    else warning.value=data.value?"状态更新失败，当前显示上次快照。正在自动重试。":"暂时无法获取节点状态，正在自动重试。";
  } finally {
    if(gen===generation){
      polling.value=false;
      timer=window.setTimeout(poll,pendingCount.value||data.value?.running||data.value?.queued?1100:4500);
    }
  }
}
async function loadTab() {
  const id=++readId;
  loading.value=true;
  try {
    if(tab.value==="history"){
      const result=await api<{items:Task[],total:number,labels?:Labels}>("history?limit="+pageSize+"&offset="+page.value*pageSize);
      if(id===readId){history.value=result.items;total.value=result.total;historyLabels.value=result.labels??{}}
    }else if(tab.value==="users"&&session.value.admin){
      const result=await api<{items:Account[]}>("users");
      if(id===readId)users.value=result.items;
    }else if(tab.value==="audit"&&session.value.admin){
      const result=await api<{items:Audit[]}>("audit?limit=50");
      if(id===readId)audit.value=result.items;
    }
  }catch(e){if(id===readId)fail(e)}
  finally{if(id===readId)loading.value=false}
}
function navigate(key: Tab) {
  if (working.value||(!publicTab(key)&&!session.value.admin))return;
  tab.value=key;sidebar.value=false;page.value=0;error.value=notice.value=warning.value="";
  modalTask.value=null;closeDialog();void loadTab();void poll();window.scrollTo(0,0);
}
function refresh() { refreshId.value++;error.value=notice.value="";void poll();void loadTab(); }
function paginate(amount:number) { page.value+=amount;void loadTab() }
async function authenticate() {
  if(working.value)return;
  error.value=notice.value="";
  if(session.value.user){
    if(!validPassword(nextPassword.value)){error.value="请输入 12 至 128 个字符的新密码。";return}
    if(nextPassword.value!==confirm.value){error.value="两次输入的新密码不一致。";return}
    if(nextPassword.value===password.value){error.value="新密码需要与当前密码不同。";return}
  }
  working.value=true;
  try{
    if(session.value.user){
      await api("password",{current_password:password.value,new_password:nextPassword.value});
      reset(blank);notice.value="密码已更新，请使用新密码登录。";
    }else reset(await api<Session>("login",{user:user.value.trim(),password:password.value}));
  }catch(e){fail(e);password.value=""}
  finally{working.value=false}
}
function changePassword(){stop();clearPasswords();error.value=notice.value="";changing.value=true}
async function logout(){
  if(working.value)return;
  stop();working.value=true;
  try{await api("logout",{});reset(blank);user.value=""}
  catch(e){fail(e);working.value=false;void poll()}
}
async function mutate(path:string,body:object,message:string,method:"POST"|"PATCH"="POST"){
  if(working.value||authOnly.value)return;
  const modal=!!action.value;
  stop();working.value=true;error.value=modalError.value=notice.value="";
  const gen=generation;
  try{
    await api(path,body,method);
    if(gen!==generation)return;
    if(path==="tasks")prompt.value="";
    closeDialog();modalTask.value=null;
    notice.value=path==="tasks"||path==="models"||path.endsWith("/cancel")?"":message;
  }catch(e){if(gen===generation)fail(e,modal)}
  finally{
    if(gen===generation){
      working.value=false;fresh.value=false;void poll();void loadTab();
    }
  }
}
function submit(){
  if(canSubmit.value)void mutate("tasks",{model:model.value,prompt:prompt.value.trim()},"任务已提交。");
}
function cancel(id:string){
  if(!fresh.value||!data.value?.tasks.some(t=>t.id===id&&canCancel(t)))return;
  void mutate("tasks/"+encodeURIComponent(id)+"/cancel",{},"已提交取消请求，请查看任务状态。");
}
function manage(m:Model) {
  if(!session.value.admin||!fresh.value||!(m.state==="absent"||canUnload(m)))return;
  const op=m.state==="absent"?"prewarm":"unload";
  if(op==="prewarm"&&restricted(m))return;
  void mutate("models",{model:m.name,action:op},label(op)+"任务已提交。");
}
function editUser(mode:AdminMode,account?:Account) {
  if(!session.value.admin||account?.user===session.value.user||working.value)return;
  closeDialog();activeUser.value=account??null;action.value=mode;
  dailyLimit.value=account?.daily_limit??0;
}
function saveUser(){
  if(!action.value||!session.value.admin||working.value)return;
  if(action.value==="create"&&!validUser(person.value)){modalError.value="用户名须为 3 至 32 位，以小写字母开头，可含数字、下划线和短横线。";return}
  if(["create","reset"].includes(action.value)&&!validPassword(tempPassword.value)){modalError.value="临时密码须为 12 至 128 个字符。";return}
  if(action.value==="create"){
    void mutate("users",{user:person.value,password:tempPassword.value,admin:newAdmin.value},"用户已创建，首次登录需要修改密码。");
    return;
  }
  const acc=activeUser.value;
  if(!acc||acc.user===session.value.user)return;
  if(action.value==="quota"){
    if(!validDailyLimit(dailyLimit.value)){modalError.value="额度须为 0 到 10,000 之间的整数。";return}
    void mutate("users/"+encodeURIComponent(acc.user),{daily_limit:dailyLimit.value},"已调整 "+acc.user+" 的每日推理额度。","PATCH");
    return;
  }
  const body=action.value==="reset"?{password:tempPassword.value}:action.value==="role"?{admin:!acc.admin}:{enabled:!acc.enabled};
  void mutate("users/"+encodeURIComponent(acc.user),body,"已更新用户 "+acc.user+"。","PATCH");
}
async function init(){
  booting.value=true;
  try{reset(await api<Session>("session"))}
  catch(e){reset(blank);fail(e)}
  finally{booting.value=false}
}
onMounted(init);
onUnmounted(stop);
</script>
<template>
  <svg width="0" height="0" class="symbols" aria-hidden="true">
    <symbol id="brand" viewBox="0 0 40 40">
      <rect width="40" height="40" rx="12" fill="currentColor"/>
      <path d="M10 13h8l5 7h7M10 27h8l5-7" stroke="#113933" fill="none" stroke-width="3" stroke-linejoin="round"/>
      <g fill="#113933"><circle cx="10" cy="13" r="2.6"/><circle cx="10" cy="27" r="2.6"/><circle cx="30" cy="20" r="3.5"/></g>
    </symbol>
  </svg>
  <main v-if="booting" class="loading">正在连接实验服务…</main>
  <main v-else-if="authOnly" class="auth">
    <section class="auth-card">
      <div class="intro">
        <div class="brand"><svg><use href="#brand"/></svg>推理调度实验室</div>
        <div><small>INFERENCE LAB</small><h1>共享一张 GPU<br>调度多个模型</h1><p>按需加载模型，复用空闲实例。<br>从任务排队到推理完成，全程可查。</p></div>
        <svg viewBox="0 0 384 144" class="art" fill="none" stroke="currentColor" stroke-width="2">
          <g stroke="#448a7d"><path d="M28 24h50q14 0 23 16l9 15q9 17 28 17h203M28 120h50q14 0 23-16l9-15q9-17 28-17M28 72h100"/><circle cx="194" cy="72" r="63" stroke-dasharray="3 7"/></g>
          <g fill="#103c37"><rect x="4" y="8" width="48" height="32" rx="7"/><rect x="4" y="56" width="48" height="32" rx="7"/><rect x="4" y="104" width="48" height="32" rx="7"/></g>
          <path d="M18 24h20M18 72h20M18 120h20M52 72h102M234 72h74"/>
          <rect x="154" y="32" width="80" height="80" rx="20" fill="#1a554b"/><rect x="172" y="50" width="44" height="44" rx="7"/>
          <path d="M185 44v6m18-6v6m-18 44v6m18-6v6m13-37h6m-6 18h6m-56-18h6m-6 18h6"/>
          <rect x="185" y="63" width="18" height="18" rx="3" fill="currentColor"/>
          <rect x="308" y="43" width="68" height="58" rx="10" fill="#103c37"/><path d="M322 60h37m-37 11h32m-32 11h22"/>
        </svg>
      </div>
      <form class="auth-form" method="post" @submit.prevent="authenticate">
        <h2>{{ forcePassword ? "设置新密码" : changing ? "修改密码" : "登录工作台" }}</h2>
        <p>{{ forcePassword?"首次登录或密码已重置，请设置新密码后重新登录。":changing?"密码更新后需要重新登录。":"使用实验室账号访问单卡推理服务。" }}</p>
        <small v-if="isLanHttp" class="http-warning">当前为 HTTP 明文连接。请仅在可信内网使用独立的测试密码。</small>
        <ElAlert v-if="notice" :title="notice" type="success" :closable="false" />
        <ElAlert v-if="error" :title="error" type="error" :closable="false" />
        <label for="account">用户名</label>
        <ElInput id="account" v-model="user" :prefix-icon="User" :disabled="!!session.user" placeholder="请输入用户名" autocomplete="username" size="large"/>
        <label for="password">{{ session.user?"当前密码":"密码" }}</label>
        <ElInput id="password" v-model="password" :prefix-icon="Key" type="password" show-password size="large" autocomplete="current-password" placeholder="请输入密码"/>
        <template v-if="session.user">
          <label for="new-password">新密码</label>
          <ElInput id="new-password" v-model="nextPassword" type="password" show-password autocomplete="new-password" size="large" placeholder="12 至 128 个字符"/>
          <label for="repeat-password">确认新密码</label>
          <ElInput id="repeat-password" v-model="confirm" type="password" autocomplete="new-password" size="large" placeholder="请再次输入新密码"/>
        </template>
        <ElButton class="wide" type="primary" native-type="submit" size="large" :loading="working"
          :disabled="!user.trim()||!password">{{ session.user?"保存新密码":"登录" }}</ElButton>
        <div v-if="session.user" class="row">
          <ElButton v-if="!forcePassword" text :disabled="working" @click="reset(session)">返回工作台</ElButton>
          <ElButton text :disabled="working" @click="logout">退出账号</ElButton>
        </div>
      </form>
    </section>
  </main>
  <div v-else class="shell">
    <button v-if="sidebar" aria-label="收起菜单" class="shade" @click="sidebar=false"></button>
    <aside :class="{open:sidebar}">
      <div class="brand"><svg><use href="#brand"/></svg>推理调度实验室</div>
      <nav>
        <template v-for="(item,key) in tabs" :key="key">
          <small v-if="sections[key]&&(session.admin||publicTab(key))">{{sections[key]}}</small>
          <button v-if="session.admin||publicTab(key)" :aria-current="tab===key?'page':undefined" :class="{current:tab===key}" @click="navigate(key)">
            <ElIcon><component :is="item.icon"/></ElIcon>{{ !session.admin&&key==="home"?"推理工作台":item.name }}
          </button>
        </template>
      </nav>
      <footer>
        <div class="row"><div class="cluster"><span class="avatar">{{ session.user?.slice(0,1).toUpperCase() }}</span>
          <div class="account"><b>{{ session.user }}</b><small>{{ session.admin?"管理员":"普通用户" }}</small></div>
        </div></div>
        <div class="row"><button @click="changePassword" :disabled="working"><ElIcon><Key/></ElIcon>修改密码</button>
          <button @click="logout" :disabled="working"><ElIcon><SwitchButton/></ElIcon>退出</button></div>
      </footer>
    </aside>
    <main class="work">
      <header class="row">
        <div class="cluster">
          <button class="mobile-nav" aria-label="展开菜单" @click="sidebar=!sidebar"><ElIcon><Expand/></ElIcon></button>
          <h1>{{ !session.admin&&tab==="home"?"推理工作台":tabs[tab].name }}</h1>
          <span v-if="data?.simulation" class="sim">模拟节点 · 无 GPU 推理</span>
        </div>
        <div class="cluster">
          <span v-if="data" :class="['badge',!fresh?'queued':data.online?'idle':'failed']">{{ !fresh?"状态待确认":data.online?"节点在线":"节点离线" }}</span>
          <small v-if="stamp" class="stamp">{{ stamp }} 更新</small>
          <ElButton :icon="Refresh" circle aria-label="刷新" :disabled="polling||working||loading" @click="refresh"/>
        </div>
      </header>
      <ElAlert v-if="warning" :title="warning" type="warning" :closable="false" />
      <ElAlert v-if="error" :title="error" type="error" @close="error=''" />
      <ElAlert v-if="notice" :title="notice" type="success" @close="notice=''" />
      <template v-if="tab==='home'&&data">
        <Overview v-if="session.admin" :data="data" :samples="samples"/>
        <div v-else class="student-summary row">
          <div class="cluster">
            <span>可选模型 <b>{{ available.filter(selectable).length }}</b></span>
            <span>排队中 <b>{{ data.queued }}</b></span>
            <span>执行中 <b>{{ data.running }}</b></span>
          </div>
          <div v-if="data.quota">今天已提交 <b>{{number(data.quota.used)}}</b> 次 · {{quotaLeft===null?"不限额":"剩余 "+number(quotaLeft)+" 次"}}</div>
        </div>
        <div :class="session.admin?'columns':'student-compose'">
          <form class="card compose" method="post" @submit.prevent="submit">
            <div class="row"><h2><ElIcon><Position/></ElIcon>提交推理任务</h2><small>我的任务 {{ pendingCount }} / {{ data.limit }}</small></div>
            <label class="field">模型
              <select v-model="model" id="model" :disabled="working">
                <option v-if="!model" value="" disabled>{{available.length?"请选择模型":"暂无可用模型"}}</option>
                <option v-for="m in available" :key="m.name" :value="m.name" :disabled="!selectable(m)">{{ m.title }}{{restricted(m)?' · 预算受限':m.state==='blocked'?' · 受限':''}}</option>
              </select>
            </label>
            <ElInput id="prompt" v-model="prompt" type="textarea" :rows="3" aria-label="问题" :disabled="working" placeholder="输入问题，例如：用一句话解释什么是模型复用。"/>
            <small v-if="quotaLeft===0" class="red" role="status">今日推理额度已用完，北京时间次日零点重置。你仍可查看任务记录。</small>
            <small v-else-if="chosen&&restricted(chosen)" class="red">该模型的显存需求未知或超出实验预算，请选用其他模型{{session.admin?"或调整调度设置":"或联系管理员"}}。</small>
            <small v-else-if="chosen?.state==='blocked'" class="red">暂时无法使用此模型，请选择其他模型。</small>
            <small v-else-if="!available.length" class="red">{{session.admin?"请在模型管理中上架模型。":"请联系管理员配置模型。"}}</small>
            <small v-else>问答保存在服务器，请勿提交敏感内容。</small>
            <div class="row">
              <small :class="{red:byteLength(prompt)>2048}">{{ byteLength(prompt) }} / 2048 字节</small>
              <ElButton id="submit" :icon="Position" type="primary" native-type="submit" :disabled="!canSubmit">提交任务</ElButton>
            </div>
          </form>
          <section v-if="session.admin" class="card">
            <div class="row"><h2><ElIcon><Cpu/></ElIcon>模型实例</h2><small>{{ available.length }} 个模型</small></div>
            <div class="scroll models"><table>
              <thead><tr><th>模型</th><th>状态</th><th>显存需求</th><th>占用 / 并发</th><th>历史加载</th><th v-if="session.admin">操作</th></tr></thead>
              <tbody>
                <tr v-for="m in available" :key="m.name">
                  <td :title="m.name">{{ m.display_name || m.name }}<small class="model-sub">{{ m.variant }}{{m.duplicate?" · "+m.name:""}}</small></td><td><span :class="['badge',m.state]">{{ label(m.state) }}</span></td>
                  <td>{{ m.mib==null?"—":gib(m.mib)+" GiB" }}</td><td>{{ m.used }} / {{ m.slots }}</td><td>{{ time(m.load_ms) }}</td>
                  <td v-if="session.admin">
                    <small v-if="m.state==='absent'&&restricted(m)" class="red">预算受限</small>
                    <ElButton v-else-if="m.state==='absent'||canUnload(m)" link type="primary" :disabled="!fresh||!data.online||working||pendingCount>=data.limit" @click="manage(m)">{{ m.state==="absent"?"预热":"回收" }}</ElButton>
                    <span v-else>—</span>
                  </td>
                </tr>
              </tbody>
            </table></div>
            <p v-if="!available.length" class="empty">{{session.admin?"请在模型管理中上架模型。":"请联系管理员配置模型。"}}</p>
            <div class="policy" v-if="session.admin">
              <label class="field">调度策略<select v-model="policy" id="policy" :disabled="policyLock">
                <option v-for="([name],code) in policies" :key="code" :value="code">{{ name }}</option>
              </select></label>
              <ElButton :disabled="policyLock||policy===data.policy" @click="mutate('policy',{policy},'调度策略已更新。')">应用</ElButton>
            </div>
            <small v-if="session.admin">{{ data.queued||data.running?"有任务正在排队或执行，结束后可切换策略。":"仅支持回收未被占用的空闲实例。" }}</small>
          </section>
        </div>
        <section class="card">
          <div class="row"><h2><ElIcon><Clock/></ElIcon>最近任务</h2><ElButton link type="primary" @click="navigate('history')">全部记录 →</ElButton></div>
          <TaskDetail v-if="currentTask" :task="currentTask" :busy="!fresh||working" :labels="data.labels" :compact="!session.admin"
            :queue="data.queue_info" :timeout="data.timeout_s" @cancel="cancel"/>
          <p v-else class="empty">提交问题后，可以在这里查看进度、回答和耗时。</p>
        </section>
      </template>
      <section v-else-if="tab==='history'" class="card">
        <div class="row"><h2>我的任务 <small>共 {{ total }} 条</small></h2>
          <a class="download" href="/api/history.csv" download><ElIcon><Download/></ElIcon>导出我的指标 CSV</a>
        </div>
        <div class="scroll"><table>
          <thead><tr><th>提交时间</th><th>模型 / 任务</th><th>状态</th><th>策略</th><th>排队</th><th>加载</th><th>生成</th><th>总耗时</th><th>输入 / 输出 Token</th><th>操作</th></tr></thead>
          <tbody><tr v-for="t in history" :key="t.id">
            <td>{{ date(t.created_at) }}</td><td>{{ modelTitle(t.model,detailLabels[t.model]) }} · {{ label(t.kind) }}</td>
            <td><span :class="['badge',t.state]">{{ label(t.state) }}</span></td><td>{{ policies[t.policy]?.[0] }}</td>
            <td>{{ time(t.wait_ms) }}</td><td>{{ time(t.load_ms) }}</td><td>{{ time(t.generation_ms) }}</td><td>{{ time(t.total_ms) }}</td>
            <td>{{ number(t.input_tokens) }} / {{ number(t.output_tokens) }}</td>
            <td><ElButton link type="primary" @click="modalTask=t.id">详情</ElButton></td>
          </tr></tbody>
        </table></div>
        <p v-if="!history.length" class="empty">{{ loading?"正在读取…":"暂无任务记录" }}</p>
        <div class="row pager"><small>按本机时区显示。CSV 最多导出最近 1,000 条记录，不含问答原文。</small><div class="cluster">
          <ElButton size="small" :disabled="!page||loading" @click="paginate(-1)">上一页</ElButton>
          {{ page+1 }} / {{ Math.max(1,Math.ceil(total/pageSize)) }}
          <ElButton size="small" :disabled="(page+1)*pageSize>=total||loading" @click="paginate(1)">下一页</ElButton>
        </div></div>
      </section>
      <template v-else-if="tab==='stats'&&data">
        <section class="card">
          <div class="row"><h2><ElIcon><Histogram/></ElIcon>我的累计用量</h2><a class="download" href="/api/history.csv" download><ElIcon><Download/></ElIcon>导出指标 CSV</a></div>
          <p v-if="data.quota" class="explain">今天已提交 {{number(data.quota.used)}} 次推理，{{quotaLeft===null?"不限额":"剩余 "+number(quotaLeft)+" 次"}}。按提交次数计数，取消仍计入额度，北京时间每日零点重置。</p>
          <div class="stats">
            <div><small>已完成任务</small><strong>{{ number(data.stats.completed) }}</strong></div>
            <div><small>已取消任务</small><strong>{{ number(data.stats.cancelled) }}</strong></div>
            <div><small>失败及异常</small><strong>{{ number(data.stats.failed) }}</strong></div>
            <div><small>输入 Token</small><strong>{{ number(data.stats.input_tokens) }}</strong></div>
            <div><small>输出 Token</small><strong>{{ number(data.stats.output_tokens) }}</strong></div>
            <div><small>平均排队时间</small><strong>{{ time(data.stats.avg_wait_ms) }}</strong></div>
          </div>
          <small>Token 和平均排队时间只统计已完成推理返回的有效指标。失败及异常包含失败、超时、中断和结果未知的任务。</small>
          <p><small>CSV 最多导出最近 1,000 条记录，不含问答原文。</small></p>
        </section>
        <PolicyComparison v-if="session.admin&&data.policy_stats" :rows="data.policy_stats"/>
      </template>
      <Resources v-else-if="session.admin&&data&&(tab==='catalog'||tab==='runtimes'||tab==='node')"
        :tab="tab" :data="data" :fresh="fresh" :samples="samples" :refresh-id="refreshId"
        @expired="fail" @changed="poll" @navigate="navigate"/>
      <Scheduling v-else-if="session.admin&&data&&(tab==='tasks'||tab==='analytics')"
        :tab="tab" :data="data" :refresh-id="refreshId" @expired="fail"/>
      <SchedulerSettings v-else-if="session.admin&&data&&tab==='settings'" :data="data" :fresh="fresh"
        :refresh-id="refreshId" @expired="fail" @changed="poll" @home="navigate('home')"/>
      <Trials v-else-if="session.admin&&tab==='trials'" :refresh-id="refreshId" @expired="fail"/>
      <section v-else-if="tab==='users'&&session.admin" class="card">
        <div class="row"><h2>账号列表 <small>{{ users.length }} 人</small></h2><ElButton :icon="UserFilled" type="primary" @click="editUser('create')">新建用户</ElButton></div>
        <div class="scroll"><table>
          <thead><tr><th>用户名</th><th>角色</th><th>账号状态</th><th>密码状态</th><th>今日提交 / 额度</th><th>创建时间</th><th>管理操作</th></tr></thead>
          <tbody><tr v-for="u of users" :key="u.user">
            <td>{{ u.user }}</td><td>{{ u.admin?"管理员":"普通用户" }}</td>
            <td><span :class="['badge',u.enabled?'idle':'failed']">{{ u.enabled?"已启用":"已停用" }}</span></td>
            <td>{{ u.must_change?"待修改":"正常" }}</td>
            <td>{{ number(u.used) }} / {{ u.daily_limit===0?"不限":number(u.daily_limit) }}</td>
            <td>{{ date(u.created_at) }}</td>
            <td v-if="u.user===session.user"><small>当前账号</small></td>
            <td v-else>
              <ElButton link type="primary" @click="editUser('quota',u)">额度</ElButton>
              <ElButton link type="primary" @click="editUser('role',u)">{{ u.admin?"移除管理权限":"设为管理员" }}</ElButton>
              <ElButton link type="primary" @click="editUser('reset',u)">重置密码</ElButton>
              <ElButton link :type="u.enabled?'danger':'primary'" @click="editUser('access',u)">{{ u.enabled?"停用":"启用" }}</ElButton>
            </td>
          </tr></tbody>
        </table></div>
      </section>
      <section v-else-if="tab==='audit'&&session.admin" class="card">
        <div class="row"><h2><ElIcon><Document/></ElIcon>操作记录</h2><small>最近 50 条</small></div>
        <div class="scroll"><table>
          <thead><tr><th>本地时间</th><th>操作账号</th><th>操作</th><th>对象</th></tr></thead>
          <tbody><tr v-for="(a,i) of audit" :key="i"><td>{{ date(a.created_at) }}</td><td>{{ a.actor }}</td><td>{{ label(a.action) }}</td><td>{{ a.target || "—" }}</td></tr></tbody>
        </table></div>
        <p v-if="!audit.length" class="empty">{{ loading?"正在读取…":"暂无记录" }}</p>
      </section>
      <div v-else class="empty">正在获取状态…</div>
    </main>
    <ElDialog :model-value="!!modalTask" title="任务详情" width="min(92vw, 760px)" @close="modalTask=null">
      <TaskDetail v-if="detail" :task="detail" :busy="working||!fresh" :labels="detailLabels"
        :queue="data?.queue_info" :timeout="data?.timeout_s" @cancel="cancel"/>
    </ElDialog>
    <ElDialog v-if="session.admin" :model-value="!!action" :title="adminTitle" width="min(92vw, 430px)"
      :close-on-click-modal="false" :close-on-press-escape="!working" :show-close="!working" @close="closeDialog">
      <form class="edit" method="post" @submit.prevent="saveUser">
        <ElAlert v-if="modalError" type="error" :title="modalError" :closable="false" />
        <template v-if="action==='create'">
          <label for="new-user">用户名</label><ElInput id="new-user" v-model="newName" autocomplete="off" placeholder="小写字母开头，3 至 32 位"/>
          <small>可使用小写字母、数字、下划线或短横线。</small>
        </template>
        <p v-else>目标账号 <b>{{ activeUser?.user }}</b></p>
        <template v-if="action==='create'||action==='reset'">
          <label for="tmp-password">临时密码</label><ElInput id="tmp-password" v-model="tempPassword" type="password" autocomplete="new-password" show-password placeholder="12 至 128 个字符"/>
          <small>请单独告知本人，登录后必须修改密码。</small>
        </template>
        <template v-else-if="action==='quota'">
          <label for="user-quota">每日推理提交次数</label>
          <input id="user-quota" v-model.number="dailyLimit" type="number" required min="0" max="10000" step="1"/>
          <small>设置为 0 表示不限额，最高可设 10,000 次。按提交计数，取消仍计入额度。北京时间每日零点重置。</small>
          <p>今日已提交 {{number(activeUser?.used)}} 次。调低额度不会中断已经提交的任务。</p>
        </template>
        <p v-else>确认{{ adminTitle }}？此操作将更改该账号的访问权限。</p>
        <div v-if="action==='create'" class="cluster"><ElSwitch v-model="newAdmin" aria-label="设为管理员"/> 设为管理员</div>
        <div class="row"><ElButton :disabled="working" @click="closeDialog">取消</ElButton><ElButton type="primary" native-type="submit" :loading="working">确认</ElButton></div>
      </form>
    </ElDialog>
  </div>
</template>
