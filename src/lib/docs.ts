/**
 * 内置文档清单：一篇文档 = 一个随包发布的 md。
 *
 * 只收 `src/assets/docs/*.md`：`?raw` 在构建期就把正文打进 bundle，
 * 运行时不读盘、不联网，也就不存在「文档内容可变」这种安全问题。
 *
 * 加一篇文档只要两步：把 md 放进 `src/assets/docs/`，再在下面追加一条。
 * 左侧索引、页面大标题、副标题都从这里取，**文档自身不要再写一级标题**。
 */

import dshPlugin from '@/assets/docs/dsh-plugin.md?raw'

/** 一篇内置文档。 */
export interface DocEntry {
  /** 稳定 id（索引项的 key） */
  id: string
  /** 大标题：左侧索引里显示的就是它 */
  title: string
  /** 标题下面的一句话：这篇要解决什么 */
  summary: string
  /** md 正文（从 `##` 起，一级标题由页面渲染） */
  markdown: string
}

/**
 * 去掉正文开头的 BOM。
 *
 * ⚠️ 不是洁癖：md 以 `<BOM>#` 开头时 `marked` 认不出那是标题，整篇会退化成一坨正文
 * （标题、列表全变成段落），而且构建期毫无报错 —— 只会在打开文档页时发现版式塌了。
 * 编辑器 / 脚本重写过这个文件时最容易带上 BOM。
 *
 * @param markdown - `?raw` 引入的原文。
 * @returns 去掉开头 BOM 的正文。
 */
function withoutBom(markdown: string): string {
  return markdown.replace(/^\uFEFF/, '')
}

/** 文档清单；第一项是打开文档页时的默认文档。 */
export const DOC_ENTRIES: readonly DocEntry[] = [
  {
    id: 'dsh-plugin',
    title: 'DeepSeek Harness 接入教程',
    summary: '装一个插件，UFO 才会显示 DSH 的灯。',
    markdown: withoutBom(dshPlugin),
  },
]
