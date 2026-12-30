<script setup lang="ts">
import { computed } from "vue";
import { ElIcon } from "element-plus";
import { Cpu, Timer, VideoPlay, Operation } from "@element-plus/icons-vue";
import { memory, gib, number, policies, type Sample, type Status } from "./domain";

const props = defineProps<{ data: Status; samples: Sample[] }>();
const mem = computed(() => memory(props.data.gpu));
const latest = computed(() => props.samples.at(-1));
const peak = computed(() => Math.max(...props.samples.map(s => s.used)));
const points = computed(() => props.samples.map(s =>
  (600 - ((latest.value?.at ?? s.at) - s.at) / 100) + "," + (40 - s.pct * .4)).join(" "));
</script>
<template>
  <section class="overview" aria-label="单卡资源概览">
    <article>
      <div class="kicker"><ElIcon><Cpu /></ElIcon>{{ data.gpu.name || "GPU 显存" }}</div>
      <div class="memory"><strong>{{ gib(data.gpu.free_mib) }}</strong> / {{ gib(data.gpu.total_mib) }} GiB <small>可用 / 总显存</small></div>
      <div class="meter" aria-hidden="true"><span :style="{width:mem.freePct+'%'}"></span><span :style="{width:mem.reservePct+'%'}"></span></div>
      <div class="legend"><span>扣预留后 {{ gib(mem.usable) }}</span><span>预留 {{ gib(data.gpu.reserve_mib) }}</span><span>已用 {{ gib(mem.used) }} GiB</span></div>
      <small v-if="data.gpu.budget_mib" class="budget">驻留估算 {{ number(data.gpu.charged_mib) }} / 预算 {{number(data.gpu.budget_mib)}} MiB</small>
    </article>
    <article><div class="kicker"><ElIcon><Operation /></ElIcon>调度策略</div>
      <strong class="strategy">{{ policies[data.policy]?.[0] ?? "—" }}</strong><small>{{ policies[data.policy]?.[1] }}</small>
    </article>
    <article><div class="kicker"><ElIcon><Timer /></ElIcon>排队中</div><strong>{{ number(data.queued) }}</strong><small>超时 {{ data.timeout_s }} 秒</small></article>
    <article><div class="kicker"><ElIcon><VideoPlay /></ElIcon>执行中</div><strong>{{ number(data.running) }}</strong><small>全部用户</small></article>
    <div class="trend">
      <div>显存占用 <b>{{ latest ? latest.pct.toFixed(1) + "%" : "—" }}</b></div>
      <svg viewBox="0 -2 600 44" preserveAspectRatio="none" role="img" aria-label="最近 60 秒显存占用率曲线，纵轴 0 至 100%">
        <path d="M0 0H600M0 20H600M0 40H600" stroke="#42716d" stroke-dasharray="3 4" />
        <polyline :points="points" fill="none" stroke="#75e5bb" stroke-width="2" vector-effect="non-scaling-stroke"/>
        <circle v-if="latest" cx="600" :cy="40-latest.pct*.4" r="2.5" fill="#75e5bb"/>
      </svg>
      <small>{{ !latest ? "采样暂停" : samples.length===1 ? "正在采样" : "近 60 秒采样峰值 " + gib(peak) + " GiB" }}</small>
    </div>
  </section>
</template>
