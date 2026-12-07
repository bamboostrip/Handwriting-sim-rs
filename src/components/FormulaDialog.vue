<script setup lang="ts">
//! 公式对话框：输入 LaTeX → 实时手写预览（防抖 200ms）+ 模板插入。
//!
//! 只负责"得到一段 LaTeX 并交给调用方"，插入位置由调用方在打开前捕获的选区决定
//! （见 `src/formula.ts`）。预览走后端 `render_formula_preview`，与正式渲染同一套
//! 排版/绘制代码，所以对话框里看到的观感就是导出后的观感。

import { computed, ref, watch } from "vue";
import { NButton, NCheckbox, NInput, NModal, NTag } from "naive-ui";
import { api, assetUrl } from "../api";
import { store } from "../store";

const props = defineProps<{ show: boolean }>();
const emit = defineEmits<{
  "update:show": [value: boolean];
  insert: [text: string];
}>();

const src = ref("");
const display = ref(false);
const previewUrl = ref("");
const previewError = ref("");
const previewing = ref(false);
let previewSeq = 0;
let timer: number | undefined;

const delim = computed(() => (display.value ? "$$" : "$"));

const templates = [
  { label: "分式", tex: "\\frac{a}{b}" },
  { label: "根式", tex: "\\sqrt{x}" },
  { label: "n 次根", tex: "\\sqrt[n]{x}" },
  { label: "上标", tex: "x^{2}" },
  { label: "下标", tex: "x_{i}" },
  { label: "求和", tex: "\\sum_{i=1}^{n} i" },
  { label: "积分", tex: "\\int_{0}^{1} f(x)\\,dx" },
  { label: "极限", tex: "\\lim_{x \\to 0} \\frac{\\sin x}{x}" },
  { label: "矩阵", tex: "\\begin{pmatrix} a & b \\\\ c & d \\end{pmatrix}" },
  { label: "方程组", tex: "\\begin{cases} x + y = 1 \\\\ x - y = 0 \\end{cases}" },
  { label: "希腊字母", tex: "\\alpha + \\beta = \\gamma" },
  { label: "向量", tex: "\\vec{v} \\cdot \\vec{w}" },
];

function schedulePreview(): void {
  previewError.value = "";
  window.clearTimeout(timer);
  timer = window.setTimeout(() => void refreshPreview(), 200);
}

async function refreshPreview(): Promise<void> {
  const text = src.value.trim();
  if (!text) {
    previewUrl.value = "";
    return;
  }
  if (!store.fontPath) {
    previewUrl.value = "";
    previewError.value = "请先在「① 内容 → 字迹」里选择手写字体";
    return;
  }
  const seq = ++previewSeq;
  previewing.value = true;
  try {
    const page = await api.renderFormulaPreview({
      src: text,
      display: display.value,
      fontPath: store.fontPath,
      fontSize: Math.max(18, Math.min(56, store.fontSize)),
      fill: store.fontColor,
    });
    if (seq !== previewSeq) return;
    previewUrl.value = `${assetUrl(page.path)}?v=${Date.now()}`;
  } catch (e) {
    if (seq !== previewSeq) return;
    previewUrl.value = "";
    previewError.value = String(e);
  } finally {
    if (seq === previewSeq) previewing.value = false;
  }
}

watch(
  () => props.show,
  (show) => {
    if (show) {
      previewUrl.value = "";
      previewError.value = "";
      schedulePreview();
    }
  },
);

function applyTemplate(tex: string): void {
  src.value = tex;
  schedulePreview();
}

function close(): void {
  emit("update:show", false);
}

function confirm(): void {
  const text = src.value.trim();
  if (!text) return;
  emit("insert", `${delim.value}${text}${delim.value}`);
  src.value = "";
  previewUrl.value = "";
  previewError.value = "";
  close();
}
</script>

<template>
  <NModal
    :show="show"
    preset="card"
    title="插入公式"
    style="width: 660px; max-width: 94vw"
    :mask-closable="false"
    @update:show="(v: boolean) => (v ? undefined : close())"
  >
    <div class="formula-dialog">
      <NInput
        v-model:value="src"
        type="textarea"
        class="formula-input"
        placeholder="例如 \frac{-b \pm \sqrt{b^2-4ac}}{2a}"
        :autosize="{ minRows: 2, maxRows: 5 }"
        @update:value="schedulePreview"
      />

      <div class="formula-options">
        <NCheckbox v-model:checked="display" @update:checked="schedulePreview">
          独立公式（<code>$$…$$</code>：分式全尺寸、上下限在正上 / 正下方）
        </NCheckbox>
        <NTag size="small" :bordered="false">插入为 {{ delim }}…{{ delim }}</NTag>
      </div>

      <div class="formula-templates">
        <NButton
          v-for="t in templates"
          :key="t.label"
          size="tiny"
          secondary
          @click="applyTemplate(t.tex)"
        >
          {{ t.label }}
        </NButton>
      </div>

      <div class="formula-preview">
        <img v-if="previewUrl" :src="previewUrl" alt="公式预览" />
        <span v-else class="formula-preview-empty">
          {{ previewing ? "预览中…" : "输入 LaTeX 后这里显示手写效果" }}
        </span>
      </div>

      <div v-if="previewError" class="formula-error">{{ previewError }}</div>
    </div>

    <template #footer>
      <div class="formula-footer">
        <span class="formula-tip">
          写错的公式会原样显示源码，并在预览顶部提示；可用「高级 → 公式」关掉识别。
        </span>
        <div class="formula-actions">
          <NButton size="small" @click="close()">取消</NButton>
          <NButton size="small" type="primary" :disabled="!src.trim()" @click="confirm()">
            插入
          </NButton>
        </div>
      </div>
    </template>
  </NModal>
</template>

<style scoped>
.formula-dialog {
  display: flex;
  flex-direction: column;
  gap: 8px;
}

.formula-input :deep(textarea) {
  font-family: ui-monospace, "Cascadia Code", Consolas, monospace;
  font-size: 13px;
  line-height: 1.5;
}

.formula-options {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  font-size: 12px;
}

.formula-templates {
  display: flex;
  flex-wrap: wrap;
  gap: 6px;
}

.formula-preview {
  min-height: 84px;
  max-height: 220px;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 8px;
  overflow: auto;
  border-radius: 6px;
  border: 1px dashed var(--border, #38453d);
  background: #ffffff;
}

.formula-preview img {
  max-width: 100%;
  image-rendering: auto;
}

.formula-preview-empty {
  font-size: 12px;
  color: #8e9e95;
}

.formula-error {
  font-size: 12px;
  color: #d9534f;
  word-break: break-all;
}

.formula-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
}

.formula-tip {
  font-size: 11.5px;
  color: var(--text-sub, #8e9e95);
}

.formula-actions {
  display: flex;
  gap: 8px;
}
</style>
