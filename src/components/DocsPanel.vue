<script setup lang="ts">
/**
 * 内置文档页：**左边文档索引、右边正文**，将来多篇文档时靠左侧切换。
 *
 * ⚠️ 正文是 `v-html`，但输入**只有随包发布的静态 md**（`lib/docs.ts` 里 `?raw` 引入）：
 * 不渲染运行时输入、不读盘、不联网。哪天要展示外部文本，必须先消毒再用。
 *
 * 一级标题由页面渲染（`entry.title`），文档自身从 `##` 写起 —— 这样标题的字号与间距
 * 只有一处说了算，md 里改不坏。
 */
import { computed, ref } from 'vue'
import { marked } from 'marked'
import { DOC_ENTRIES, type DocEntry } from '@/lib/docs'

const props = withDefaults(
  defineProps<{
    /** 文档清单；默认取内置清单（单测可以塞假的进来看索引与切换） */
    entries?: readonly DocEntry[]
  }>(),
  { entries: () => DOC_ENTRIES }
)

/** 当前文档 id。 */
const activeId = ref(props.entries[0]?.id ?? '')

/** 当前文档：id 失效时退回第一篇，避免整页空白。 */
const active = computed(
  () => props.entries.find(entry => entry.id === activeId.value) ?? props.entries[0]
)

/** 转好的 HTML：内容是静态文本，`marked` 只做语法转换。 */
const html = computed(() => (active.value ? marked.parse(active.value.markdown, { async: false }) : ''))
</script>

<template>
  <div class="docs">
    <!--
      索引列（左）：一条也照常显示 —— 位置固定下来，将来加文档时不会忽然多出一栏。
      索引里**只放文档大标题**，不加摘要：左侧要的是一眼扫过去的目录，不是简介。
    -->
    <nav class="docs__nav" aria-label="文档列表">
      <p class="docs__nav-title">文档</p>
      <ul class="docs__list">
        <li v-for="entry in props.entries" :key="entry.id">
          <button
            type="button"
            class="docs__item"
            :class="{ 'docs__item--active': entry.id === active?.id }"
            :aria-current="entry.id === active?.id ? 'page' : undefined"
            @click="activeId = entry.id"
          >
            {{ entry.title }}
          </button>
        </li>
      </ul>
    </nav>

    <!-- 正文列（右）：自己能滚，左侧索引不跟着跑。 -->
    <article v-if="active" class="docs__main">
      <div class="docs__inner">
        <header class="docs__head">
          <h1 class="docs__title">{{ active.title }}</h1>
          <p class="docs__summary">{{ active.summary }}</p>
        </header>
        <!-- eslint-disable-next-line vue/no-v-html -- 只渲染随包静态 md，见组件注释 -->
        <div class="docs__body" v-html="html" />
      </div>
    </article>
  </div>
</template>

<style scoped>
/* 两列都吃满高度、各自滚动：外层（`.main-window--wide`）不滚，缺一个 min-height:0 就会
 * 被正文顶开，退化成「整页滚动、索引跑出视口」。 */
.docs {
  display: flex;
  flex: 1;
  width: 100%;
  max-width: 900px;
  margin: 0 auto;
  min-height: 0;
  gap: 28px;
}

/* 索引列：固定宽度、自己的滚动条；分隔线用边框而不是背景，浅色主题下也不会糊。 */
.docs__nav {
  flex: none;
  width: 196px;
  padding-right: 20px;
  border-right: 1px solid var(--ufo-border);
  overflow-y: auto;
  scrollbar-width: var(--ufo-scrollbar-w);
  scrollbar-color: var(--ufo-scroll-thumb) transparent;
}

.docs__nav-title {
  margin: 0 0 8px;
  color: var(--ufo-muted);
  font-size: 11px;
  font-weight: 600;
  letter-spacing: 0.08em;
  text-transform: uppercase;
}

.docs__list {
  display: flex;
  flex-direction: column;
  gap: 2px;
  margin: 0;
  padding: 0;
  list-style: none;
}

.docs__item {
  width: 100%;
  padding: 7px 9px;
  border: 0;
  border-radius: 8px;
  background: transparent;
  color: var(--ufo-text);
  font-size: 13px;
  line-height: 1.45;
  text-align: left;
  cursor: pointer;
}

.docs__item:hover {
  background: var(--ufo-overlay-raised);
}

.docs__item:focus-visible {
  outline: 2px solid var(--ufo-ring);
  outline-offset: -2px;
}

.docs__item--active {
  background: var(--ufo-accent-soft);
  color: var(--ufo-accent-text);
  font-weight: 600;
}

.docs__main {
  flex: 1;
  min-width: 0;
  overflow-y: auto;
  scrollbar-width: var(--ufo-scrollbar-w);
  scrollbar-color: var(--ufo-scroll-thumb) transparent;
}

/* 阅读版心：整列都用来放正文（`.docs` 已经封顶 900px，行长不会再宽下去）。 */
.docs__inner {
  max-width: 100%;
  padding-bottom: 8px;
}

.docs__head {
  margin-bottom: 18px;
}

.docs__title {
  margin: 0;
  color: var(--ufo-heading);
  font-size: 24px;
  font-weight: 600;
  line-height: 1.3;
  letter-spacing: -0.01em;
}

.docs__summary {
  margin: 6px 0 0;
  color: var(--ufo-muted);
  font-size: 13px;
}

.docs__body {
  color: var(--ufo-text);
  font-size: 13px;
  line-height: 1.75;
}

.docs__body :deep(h2) {
  margin: 24px 0 8px;
  padding-bottom: 6px;
  border-bottom: 1px solid var(--ufo-border);
  color: var(--ufo-heading);
  font-size: 15px;
  font-weight: 600;
}

.docs__body :deep(h3) {
  margin: 18px 0 6px;
  color: var(--ufo-heading);
  font-size: 13px;
  font-weight: 600;
}

.docs__body :deep(p) {
  margin: 9px 0;
}

/* Tailwind 的 preflight 把列表的项目符号一起清掉了 —— 这里必须显式还回来，
 * 否则「1. 2. 3.」会变成三行普通文本，安装步骤读起来像没编号。 */
.docs__body :deep(ul),
.docs__body :deep(ol) {
  margin: 9px 0;
  padding-left: 22px;
}

.docs__body :deep(ul) {
  list-style: disc;
}

.docs__body :deep(ol) {
  list-style: decimal;
}

.docs__body :deep(li) {
  margin: 5px 0;
}

.docs__body :deep(li::marker) {
  color: var(--ufo-muted);
}

.docs__body :deep(strong) {
  color: var(--ufo-heading);
  font-weight: 600;
}

.docs__body :deep(a) {
  color: var(--ufo-accent-text);
  text-decoration: underline;
  text-underline-offset: 2px;
}

.docs__body :deep(code) {
  padding: 1px 5px;
  border-radius: 4px;
  background: var(--ufo-input);
  color: var(--ufo-heading);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12px;
}

.docs__body :deep(pre) {
  margin: 12px 0;
  padding: 10px 12px;
  overflow-x: auto;
  border: 1px solid var(--ufo-border);
  border-radius: var(--ufo-radius);
  background: var(--ufo-input);
  scrollbar-width: var(--ufo-scrollbar-w);
  scrollbar-color: var(--ufo-scroll-thumb) transparent;
}

.docs__body :deep(pre code) {
  padding: 0;
  background: none;
  font-size: 12px;
  line-height: 1.6;
}

.docs__body :deep(blockquote) {
  margin: 12px 0;
  padding: 2px 0 2px 12px;
  border-left: 3px solid var(--ufo-border-strong);
  color: var(--ufo-muted);
}

.docs__body :deep(table) {
  width: 100%;
  margin: 12px 0;
  border-collapse: collapse;
  font-size: 12.5px;
}

.docs__body :deep(th),
.docs__body :deep(td) {
  padding: 6px 10px;
  border-bottom: 1px solid var(--ufo-border);
  text-align: left;
  vertical-align: top;
}

.docs__body :deep(th) {
  color: var(--ufo-muted);
  font-weight: 600;
  white-space: nowrap;
}
</style>
