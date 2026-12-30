<script setup lang="ts">
import { computed } from "vue";
import { ElButton } from "element-plus";
import DecisionLog from "./DecisionLog.vue";
import { canCancel, date, label, modelTitle, number, policies, time, type QueueInfo, type Task, type Labels } from "./domain";

const props = defineProps<{ task: Task; busy: boolean; queue?: QueueInfo | null; timeout?: number; labels?: Labels; compact?: boolean }>();
defineEmits<{ cancel: [id: string] }>();
const metrics = computed(() => {
  const t = props.task;
  return [["策略", policies[t.policy]?.[0] ?? "—"], ["实例复用", t.warm == null ? "—" : t.warm ? "是" : "否"],
    ["排队", time(t.wait_ms)], ["加载", time(t.load_ms)], ["生成", time(t.generation_ms)],
    ["总耗时", time(t.total_ms)], ["输入 Token", number(t.input_tokens)], ["输出 Token", number(t.output_tokens)]];
});
</script>
<template>
  <section class="task">
    <div class="row"><div class="cluster"><b>{{ modelTitle(task.model,labels?.[task.model]) }}</b><span class="muted">{{ label(task.kind) }}</span>
      <span :class="['badge',task.state]">{{ label(task.state) }}</span></div>
      <ElButton v-if="canCancel(task)" size="small" type="danger" plain :disabled="busy" @click="$emit('cancel',task.id)">取消任务</ElButton>
      <small v-else>{{ date(task.created_at) }}</small>
    </div>
    <div v-if="task.state==='queued' && queue" class="queue-hint">
      <div class="cluster"><b>已等待 {{ time(queue.wait_ms) }}</b>
        <span v-if="timeout">排队上限 {{ timeout }} 秒</span>
        <span v-if="queue.protected">已优先保障本任务</span>
      </div>
      <p>{{ queue.reason }}{{ queue.ahead ? "另有 "+number(queue.ahead)+" 个更早提交的任务在排队。" : "没有更早提交的任务在排队。" }}</p>
      <small v-if="task.policy!=='fifo'">实际执行顺序会随模型驻留和资源情况调整。</small>
    </div>
    <p v-else-if="task.reason&&(!compact||!['running','succeeded'].includes(task.state))" class="explain">{{ task.reason }}</p>
    <p v-if="task.prompt" class="preserve prompt"><b>提问</b>{{ task.prompt }}</p>
    <div v-if="task.answer" class="preserve answer">{{ task.answer }}</div>
    <div v-if="compact" class="metrics">
      <span>排队 <b>{{ time(task.wait_ms) }}</b></span>
      <span>总耗时 <b>{{ time(task.total_ms) }}</b></span>
    </div>
    <div v-else class="metrics"><span v-for="[name,value] of metrics" :key="name">{{ name }} <b>{{ value }}</b></span></div>
    <details :key="task.id" class="trace">
      <summary>{{ compact?"查看耗时与调度过程":"调度时间线" }}</summary>
      <div v-if="compact" class="metrics"><span v-for="[name,value] of metrics" :key="name">{{ name }} <b>{{ value }}</b></span></div>
      <DecisionLog :events="task.events"/>
    </details>
  </section>
</template>
<style scoped>
.trace{margin-top:14px}
summary{color:var(--el-color-primary);font-weight:600;font-size:13px;cursor:pointer;width:fit-content}
</style>
