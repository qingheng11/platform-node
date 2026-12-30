export interface Session { user: string | null; admin: boolean; must_change: boolean }
export interface Quota { daily_limit:number; used:number }
export interface User extends Session, Quota { user: string; enabled: boolean; created_at: string }
export interface Audit { actor: string; action: string; target: string; created_at: string }
export type Policy = "cost" | "warm" | "fifo";
export interface ModelLabel { display_name?: string; variant?: string }
export type Labels = Record<string,ModelLabel>;
export function modelTitle(name: string, item?: ModelLabel) {
  return [item?.display_name || name, item?.variant].filter(Boolean).join(" · ");
}
export function activeModels(models: Model[]) {
  return models.filter(m=>m.enabled!==false);
}
export function modelOptions(models: Model[]) {
  const titles=models.map(m=>modelTitle(m.name,m));
  const counts=new Map<string,number>();
  for(const title of titles)counts.set(title,(counts.get(title)??0)+1);
  return models.map((m,i)=>{
    const duplicate=(counts.get(titles[i])??0)>1;
    return {...m,duplicate,title:titles[i]+(duplicate?" · "+m.name:"")};
  });
}
export interface Model extends ModelLabel {
  name: string;
  enabled?: boolean;
  state: "idle" | "ready" | "busy" | "loading" | "blocked" | "absent";
  mib: number | null;
  load_ms: number | null;
  slots: number;
  used: number;
}
export interface DecisionEvent { at_ms: number; stage: string; detail: string }
export interface Task {
  id: string; model: string; state: string; kind: string; reason: string;
  policy: Policy; warm: boolean | null; created_at: string;
  prompt: string | null; answer: string | null;
  wait_ms: number | null; load_ms: number | null; generation_ms: number | null;
  total_ms: number | null; input_tokens: number | null; output_tokens: number | null;
  events?: DecisionEvent[];
}
export interface Stats {
  completed: number; failed: number; cancelled: number;
  input_tokens: number | null; output_tokens: number | null; avg_wait_ms: number | null;
}
export interface QueueInfo {
  ahead: number; wait_ms: number; reason: string; protected: boolean;
}
export interface PolicyStats {
  policy: Policy; completed: number; failed: number; cancelled: number;
  avg_wait_ms: number | null; avg_load_ms: number | null; avg_total_ms: number | null;
  warm_hits: number; warm_known: number;
}
export interface Status {
  user: string; admin: boolean; simulation: boolean; online: boolean;
  policy: Policy; timeout_s: number; limit: number; queued: number; running: number;
  gpu: { name: string; total_mib: number | null; free_mib: number | null; reserve_mib: number;
    budget_mib?: number; charged_mib?: number | null };
  quota?: Quota;
  models: Model[]; tasks: Task[]; stats: Stats; labels?: Labels;
  queue_info?: QueueInfo | null; policy_stats?: PolicyStats[];
}
export const policies: Record<Policy, [string, string]> = {
  cost: ["代价优先", "综合加载代价和排队时间"],
  warm: ["驻留优先", "优先复用已加载的实例"],
  fifo: ["先来先服务", "按照任务到达顺序调度"]
};
const labels: Record<string, string> = {
  idle: "空闲", ready: "就绪", busy: "使用中", loading: "加载中", blocked: "受限", absent: "未加载",
  queued: "排队中", running: "执行中", cancelling: "取消中", cancelled: "已取消",
  expired: "已超时", unknown: "结果待确认", failed: "失败", succeeded: "已完成", interrupted: "已中断",
  infer: "推理", prewarm: "预热", unload: "回收",
  "system.bootstrap": "初始化管理员", "user.create": "创建用户", "user.enable": "启用账号",
  "user.disable": "停用账号", "user.promote": "授予管理权限", "user.demote": "移除管理权限",
  "user.reset_password": "重置密码", "user.change_password": "修改密码", "auth.login": "登录",
  "auth.logout": "退出登录", "policy.set": "更改策略", "model.prewarm": "模型预热", "model.unload": "实例回收",
  "model.enable": "上架模型", "model.disable": "下架模型", "model.archive": "归档模型", "model.restore": "恢复模型",
  "model.edit": "修改模型名称", "model.import": "导入模型", "model.download": "下载模型",
  "model.cancel_download": "取消下载", "settings.set": "调整调度参数", "user.quota": "调整每日额度",
  "model.purge": "清理模型文件", "model.idle_release":"空闲自动回收"
};
export function budgetBlocked(model:Pick<Model,"mib">,budget?:number) {
  return !!budget && (!known(model.mib)||!model.mib||model.mib>budget);
}
export function remaining(q?:Quota) {
  return q && q.daily_limit>0 && known(q.used) ? Math.max(q.daily_limit-q.used,0) : null;
}
export function validDailyLimit(value:unknown):value is number {
  return Number.isInteger(value)&&known(value)&&value<=10000;
}
export interface Settings {
  timeout_s:number; max_wait:number; reserve_mib:number; budget_mib:number; idle_s:number;
}
export function settingsError(s:Settings,gpu:Status["gpu"]) {
  if (![s.timeout_s,s.max_wait,s.reserve_mib,s.budget_mib,s.idle_s].every(Number.isSafeInteger))
    return "请填写全部参数，并使用整数。";
  if (s.timeout_s<10||s.timeout_s>1800) return "排队超时应为 10 到 1,800 秒。";
  if (s.max_wait<0||s.max_wait>=s.timeout_s) return "等待保护时间应大于等于 0 且小于排队超时。";
  if (s.idle_s<10||s.idle_s>600) return "空闲回收时间应为 10 到 600 秒。";
  if (s.reserve_mib<0||s.reserve_mib>8192) return "预留显存应为 0 到 8,192 MiB。";
  if (s.budget_mib!==0&&s.budget_mib<256) return "实验预算至少为 256 MiB，填 0 可关闭预算限制。";
  if (known(gpu.total_mib) && (s.reserve_mib>=gpu.total_mib || s.reserve_mib+s.budget_mib>gpu.total_mib))
    return "预留后需有可用显存，实验预算不能超过剩余容量。";
  if (s.budget_mib && known(gpu.charged_mib) && s.budget_mib<gpu.charged_mib)
    return "实验预算低于当前驻留模型的显存估算总量，请先回收空闲实例或调高预算。";
  return "";
}
export const label = (key: string) => Object.hasOwn(labels, key) ? labels[key] : key;
export const pending = (task: Task) => ["queued", "running", "cancelling"].includes(task.state);
export const canCancel = (task: Task) => task.state === "queued" || task.state === "running";
export const canUnload = (m: Model) => m.state === "idle" && m.used === 0;
export const validUser = (text: string) => /^[a-z][a-z0-9_-]{2,31}$/.test(text);
export function validPassword(value: string) {
  const len = Array.from(value).length;
  return len >= 12 && len <= 128 && !!value.trim() && !value.includes("\0");
}
export const byteLength = (s: string) => new TextEncoder().encode(s.trim()).length;
export const validPrompt = (s: string) => !!s.trim() && !s.includes("\0") && byteLength(s) <= 2048;
export const known = (n: unknown): n is number => typeof n === "number" && Number.isFinite(n) && n >= 0;
export const number = (n: unknown) => known(n) ? n.toLocaleString("zh-CN") : "—";
export const time = (ms: unknown) => !known(ms) ? "—" : ms >= 1000 ? (ms / 1000).toFixed(2) + " s" : Math.round(ms) + " ms";
export const gib = (mib: unknown) => known(mib) ? (mib / 1024).toFixed(2) : "—";
export const lanHttp = (protocol: string, host: string) =>
  protocol === "http:" && !["localhost", "127.0.0.1", "[::1]"].includes(host);
export function reusePercent(row: Pick<PolicyStats,"warm_hits"|"warm_known">) {
  const { warm_hits: hits, warm_known: samples } = row;
  return known(hits) && known(samples) && samples > 0 && hits <= samples
    ? Math.round(1000 * hits / samples) / 10 : null;
}
export interface Sample { at: number; used: number; pct: number }
export function sampleMemory(samples: Sample[], gpu: Status["gpu"], at: number): Sample[] {
  const { used, usedPct } = memory(gpu);
  if (used === null) return [];
  // Never connect samples across a stalled network or a sleeping browser tab.
  const last = samples.at(-1);
  const recent = last && at >= last.at && at - last.at < 8000
    ? samples.filter(s => at - s.at <= 60000 && s.at < at) : [];
  return [...recent, {at, used, pct:usedPct}];
}
export function date(iso: string) {
  const timestamp = Date.parse(iso);
  if (!Number.isFinite(timestamp)) return "—";
  return new Date(timestamp).toLocaleString("zh-CN", {
    year: "numeric", month: "2-digit", day: "2-digit", hour: "2-digit",
    minute: "2-digit", second: "2-digit", hour12: false
  });
}
export function memory(gpu: Status["gpu"]) {
  const { total_mib: total, free_mib: free, reserve_mib: reserve } = gpu;
  if (!known(total) || !known(free) || !known(reserve) || !total || free > total)
    return { usable: null, used: null, usedPct: 0, freePct: 0, reservePct: 0 };
  const usable = Math.max(0, free - reserve);
  return { usable, used: total - free, usedPct: (total - free) / total * 100,
    freePct: usable / total * 100, reservePct: Math.min(free, reserve) / total * 100 };
}
