<script setup lang="ts">
import { ElIcon } from "element-plus";
import { Operation } from "@element-plus/icons-vue";
import { number, policies, reusePercent, time, type PolicyStats } from "./domain";

defineProps<{ rows: PolicyStats[]; global?: boolean }>();
</script>
<template>
  <section class="card comparison">
    <div class="row">
      <h2><ElIcon><Operation/></ElIcon>调度策略对比</h2>
      <small>{{global ? "所选时段 · 全部用户" : "本人全部推理任务"}}</small>
    </div>
    <div class="scroll">
      <table>
        <thead><tr>
          <th>策略</th><th>已完成</th><th>失败及异常</th><th>已取消</th><th>实例复用率</th>
          <th>平均排队</th><th>平均加载</th><th>平均总耗时</th>
        </tr></thead>
        <tbody><tr v-for="row in rows" :key="row.policy">
          <td>{{ policies[row.policy]?.[0] }}</td>
          <td data-title="已完成">{{ number(row.completed) }}</td>
          <td data-title="失败及异常">{{ number(row.failed) }}</td>
          <td data-title="已取消">{{ number(row.cancelled) }}</td>
          <td data-title="实例复用率">
            <div v-if="reusePercent(row)!==null" class="reuse">
              <span class="reuse-track" aria-hidden="true"><i :style="{width:reusePercent(row)+'%'}"></i></span>
              {{ reusePercent(row) }}% <small>({{ number(row.warm_hits) }}/{{ number(row.warm_known) }})</small>
            </div>
            <span v-else>—</span>
          </td>
          <td data-title="平均排队">{{ time(row.avg_wait_ms) }}</td>
          <td data-title="平均加载">{{ time(row.avg_load_ms) }}</td>
          <td data-title="平均总耗时">{{ time(row.avg_total_ms) }}</td>
        </tr></tbody>
      </table>
    </div>
    <small>复用率为复用次数除以已知复用状态的次数。复用率和耗时仅统计已完成且返回对应指标的推理，无有效数据时显示“—”。</small>
    <small>不同策略的任务量、模型和问题可能不同。对比性能时，请使用相同的测试任务和初始显存条件。</small>
  </section>
</template>
