// @vitest-environment happy-dom

/**
 * 文档页的护栏：左边索引只列大标题、右边正文用清单里的标题与摘要，
 * 点索引能换文档，md 里不再自带一级标题。
 *
 * 这里不测样式（视觉靠截图与打开主窗看），只锁住「清单与渲染器对得上」——
 * 一篇空文档、一条失效的 `?raw` 引入、或者 md 里多写了一个 `#`，构建期都不会报错，
 * 只会在打开文档页时发现版式塌了。
 */

import { mount } from '@vue/test-utils'
import { describe, expect, it } from 'vitest'
import DocsPanel from './DocsPanel.vue'
import { DOC_ENTRIES, type DocEntry } from '@/lib/docs'

const fakeDocs: DocEntry[] = [
  {
    id: 'alpha',
    title: 'Alpha 平台接入教程',
    summary: '装插件才有灯。',
    markdown: '## 怎么装\n\n1. 打开插件页。\n2. 选中目录。',
  },
  {
    id: 'beta',
    title: 'Beta 平台接入教程',
    summary: '不装就没有灯。',
    markdown: '## 不装会怎样\n\n**没有这盏灯。**',
  },
]

describe('DocsPanel', () => {
  it('内置文档都有大标题与摘要，且正文不再自带一级标题', () => {
    expect(DOC_ENTRIES.length).toBeGreaterThan(0)
    for (const entry of DOC_ENTRIES) {
      expect(entry.id).not.toBe('')
      expect(entry.title).not.toBe('')
      expect(entry.summary).not.toBe('')
      // 一级标题由页面渲染：正文自带 `# ` 会出现两个 h1，字号与间距也就没人说了算。
      expect(entry.markdown.trim().startsWith('# ')).toBe(false)
      expect(entry.markdown.length).toBeGreaterThan(80)
    }
  })

  it('索引在左、正文在右，索引项只写大标题', () => {
    const wrapper = mount(DocsPanel, { props: { entries: fakeDocs } })

    const root = wrapper.get('.docs')
    expect(root.element.firstElementChild?.classList.contains('docs__nav')).toBe(true)
    expect(root.element.lastElementChild?.classList.contains('docs__main')).toBe(true)

    const items = wrapper.findAll('.docs__item')
    expect(items).toHaveLength(2)
    // 只显示大标题：摘要留在右侧正文的副标题里，不进索引。
    expect(items[0].text()).toBe('Alpha 平台接入教程')
    expect(items[0].text()).not.toContain('装插件才有灯。')
  })

  it('正文的标题与摘要来自当前文档', () => {
    const wrapper = mount(DocsPanel, { props: { entries: fakeDocs } })

    expect(wrapper.get('.docs__title').text()).toBe('Alpha 平台接入教程')
    expect(wrapper.get('.docs__summary').text()).toBe('装插件才有灯。')
    // md 里的 h2 正常渲染，且整页只有一个 h1。
    expect(wrapper.findAll('h1')).toHaveLength(1)
    expect(wrapper.get('.docs__body h2').text()).toBe('怎么装')
  })

  it('点索引切换文档，选中态跟着走', async () => {
    const wrapper = mount(DocsPanel, { props: { entries: fakeDocs } })

    expect(wrapper.findAll('.docs__item')[0].attributes('aria-current')).toBe('page')

    await wrapper.findAll('.docs__item')[1].trigger('click')

    expect(wrapper.get('.docs__title').text()).toBe('Beta 平台接入教程')
    expect(wrapper.get('.docs__body h2').text()).toBe('不装会怎样')
    expect(wrapper.findAll('.docs__item')[1].attributes('aria-current')).toBe('page')
  })

  it('只有一篇时索引也照常显示（位置固定，加文档时不会忽然多出一栏）', () => {
    const wrapper = mount(DocsPanel)

    expect(wrapper.find('nav[aria-label="文档列表"]').exists()).toBe(true)
    expect(wrapper.findAll('.docs__item')).toHaveLength(DOC_ENTRIES.length)
  })
})
