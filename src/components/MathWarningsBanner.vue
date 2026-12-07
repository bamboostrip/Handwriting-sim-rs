<script setup lang="ts">
//! 公式诊断横幅：**不阻断渲染**，只告诉用户"哪几处 `$…$` 没看懂"。
//!
//! 与 ErrorBanner 区分：这里不是失败——公式会原样显示源码，导出照常。

import { ref } from "vue";
import { NButton } from "naive-ui";
import { store } from "../store";

const expanded = ref(false);

function close(): void {
  store.mathWarnings = [];
  expanded.value = false;
}
</script>

<template>
  <div v-if="store.mathWarnings.length > 0" class="math-banner">
    <span class="math-banner-icon">ƒ</span>
    <span class="math-banner-text">
      有 {{ store.mathWarnings.length }} 处公式无法识别，已按源码显示（不影响其余内容与导出）
    </span>
    <div class="math-banner-actions">
      <NButton size="tiny" quaternary @click="expanded = !expanded">
        {{ expanded ? "收起" : "查看" }}
      </NButton>
      <NButton size="tiny" quaternary @click="close()">关闭</NButton>
    </div>

    <ul v-if="expanded" class="math-banner-list">
      <li v-for="(w, i) in store.mathWarnings" :key="i">
        <span class="math-where">
          {{ w.region == null ? "正文" : `区域 ${w.region + 1}` }} · 第 {{ w.para + 1 }} 段
        </span>
        <span class="math-msg">{{ w.message }}</span>
        <code v-if="w.src" class="math-src">{{ w.src }}</code>
      </li>
    </ul>
  </div>
</template>

<style scoped>
.math-banner {
  display: flex;
  align-items: center;
  flex-wrap: wrap;
  gap: 8px;
  padding: 6px 10px;
  border: 1px solid rgba(222, 165, 72, 0.45);
  border-radius: 7px;
  background: rgba(222, 165, 72, 0.1);
  color: var(--text-main);
  font-size: 12px;
  line-height: 1.4;
  flex-shrink: 0;
}

.math-banner-icon {
  flex-shrink: 0;
  font-weight: 700;
  font-style: italic;
  color: #d0a046;
}

.math-banner-text {
  flex: 1;
  min-width: 0;
}

.math-banner-actions {
  display: flex;
  align-items: center;
  gap: 6px;
  flex-shrink: 0;
}

.math-banner-list {
  width: 100%;
  margin: 2px 0 0;
  padding-left: 18px;
  font-size: 11.5px;
  color: var(--text-sub, #8e9e95);
}

.math-banner-list li {
  margin-top: 2px;
}

.math-where {
  color: var(--text-main);
  margin-right: 6px;
}

.math-msg {
  margin-right: 6px;
}

.math-src {
  font-family: ui-monospace, Consolas, monospace;
  opacity: 0.85;
}
</style>
