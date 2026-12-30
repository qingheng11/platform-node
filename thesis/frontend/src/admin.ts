import type {Policy, PolicyStats, Task} from "./domain";

export interface Artifact {
  name: string; display_name: string; variant: string; enabled: boolean; archived: boolean;
  runtime: string; size_bytes: number; sha256: string; purgeable?: boolean;
}
export interface Candidate {
  filename: string; size_bytes: number; display_name: string; variant: string; error?: string|null;
}
export interface Runtime { id: string; models: string[]; files: number; size_bytes: number; automatic:boolean }
export interface Job {
  kind: "download"|"import"|"enable"|"purge"; state: "running"|"succeeded"|"failed"|"cancelled";
  filename: string; received: number; total: number|null; message: string;
}
export interface Catalog {
  models: Artifact[]; runtimes: Runtime[]; imports: Candidate[]; job: Job|null; inbox: string; error?:string;
  disk?: {total_bytes:number; free_bytes:number; models_bytes:number; imports_bytes:number; reclaimable_bytes:number};
}
export type CatalogAction="enable"|"disable"|"archive"|"restore"|"edit"|"purge";
export type Stage="published"|"offline"|"archived";
export const stageOf=(m:Artifact):Stage=>m.archived?"archived":m.enabled?"published":"offline";
export const validId=(s:string)=>/^[a-z0-9][a-z0-9_.-]{0,47}$/i.test(s);
export const validDisplay=(s:string)=>Array.from(s.trim()).length>0&&Array.from(s.trim()).length<=96&&!/[\p{C}\p{Zl}\p{Zp}]/u.test(s.trim());
export const validFile=(s:string)=>/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,116}\.gguf$/.test(s);
export const validDigest=(s:string)=>/^[a-f0-9]{64}$/i.test(s);
export function suggestId(filename:string) {
  return filename.replace(/\.gguf$/i,"").replace(/[^a-zA-Z0-9_.-]+/g,"-").replace(/^[_.-]+/,"").slice(0,48);
}
export function downloadFile(link:string) {
  try {
    const file=decodeURIComponent(new URL(link).pathname.split("/").pop()||"");
    return validFile(file)?file:"";
  } catch { return ""; }
}
export function validLink(link:string) {
  try {
    const u=new URL(link);
    const hf=u.hostname==="huggingface.co";
    const ms=["modelscope.cn","www.modelscope.cn"].includes(u.hostname);
    const path=ms?u.pathname.slice("/models".length):u.pathname;
    return !/[^\x21-\x7e]|[\\#]/.test(link)&&u.protocol==="https:"&&!u.username&&!u.password&&!u.port&&
      (hf||(ms&&u.pathname.startsWith("/models/")))&&(!u.search||u.search==="?download=true")&&
      /^\/[\w.-]+\/[\w.-]+\/resolve\/[\w.-]+\/(?:[\w.-]+\/)*[\w.-]+\.gguf$/.test(path);
  } catch { return false; }
}
export function fileSize(bytes:number|null) {
  if(typeof bytes!=="number"||!Number.isFinite(bytes)||bytes<0) return "—";
  const index=Math.min(4,Math.max(0,Math.floor(Math.log2(bytes)/10)));
  return (bytes/1024**index).toFixed(index===0?0:2)+" "+["B","KiB","MiB","GiB","TiB"][index];
}
export type GlobalTask=Omit<Task,"prompt"|"answer"|"reason">&{user:string};
export interface TaskPage {items:GlobalTask[]; total:number}
export interface Metrics extends Omit<PolicyStats,"policy"> {
  active:number; submitted:number; users:number; input_tokens:number|null; output_tokens:number|null;
  avg_generation_ms:number|null; loads:number; prewarms:number; unloads:number; evictions:number;
  throughput_rps:number|null; elapsed_ms:number|null;
}
export interface Analytics {
  since:string|null; as_of:string;
  summary:Metrics; policies:Array<Metrics&{policy:Policy}>; models:Array<Metrics&{model:string}>;
  samples:Array<{at:string;used_mib:number;total_mib:number}>; peak_mib:number|null;
}
export const intervals={all:"全部",hour:"近 1 小时",day:"近 24 小时",custom:"指定起点"};
export function sinceTime(period:keyof typeof intervals,custom:string,now=Date.now()) {
  if(period==="all")return "";
  const start=period==="custom"?Date.parse(custom):now-(period==="hour"?1:24)*3600000;
  return !Number.isFinite(start)||start>now?null:new Date(start).toISOString();
}
export function chartPaths(samples:Analytics["samples"]) {
  const points=samples.map(s=>({at:Date.parse(s.at),pct:100*s.used_mib/s.total_mib}))
    .filter(s=>Number.isFinite(s.at)&&s.pct>=0&&s.pct<=100).sort((a,b)=>a.at-b.at);
  if(!points.length) return [];
  const span=points.at(-1)!.at-points[0].at;
  return points.map(p=>({x:span?(p.at-points[0].at)/span*600:300,y:100-p.pct}));
}
