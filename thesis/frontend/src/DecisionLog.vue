<script setup lang="ts">
import { time, type DecisionEvent } from "./domain";
defineProps<{ events?:DecisionEvent[] }>();
const stages:Record<string,string> = {
  queued:"入队", dispatch:"选中", evict:"回收", execute:"执行", retry:"重排", result:"实例", finish:"结束"
};
</script>
<template>
  <ol v-if="events?.length" class="decision-log" aria-label="调度时间线">
    <li v-for="(event,index) in events" :key="index">
      <time>+{{time(event.at_ms)}}</time>
      <strong>{{stages[event.stage]??event.stage}}</strong>
      <span>{{event.detail}}</span>
    </li>
  </ol>
  <p v-else class="explain">这条任务还没有调度事件。</p>
</template>
<style scoped>
.decision-log{margin:15px 0 0;padding:0;list-style:none;font-size:13px}
li{position:relative;display:grid;grid-template-columns:88px 40px 1fr;gap:6px;padding:0 0 16px 19px}
li:last-child{padding-bottom:0}
li:before{content:"";position:absolute;left:0;top:6px;width:8px;height:8px;border-radius:50%;background:var(--el-color-primary);box-shadow:0 0 0 3px #d9f2ea}
li:not(:last-child):after{content:"";position:absolute;left:3px;top:17px;bottom:-3px;border-left:2px solid #d9f2ea}
time{color:var(--sub)}
span{overflow-wrap:anywhere}
@media(max-width:600px){li{grid-template-columns:88px 1fr}span{grid-column:1/-1}}
</style>
