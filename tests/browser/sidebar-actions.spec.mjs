import { expect, test } from '@playwright/test'

test.use({ launchOptions: { ignoreDefaultArgs: ['--hide-scrollbars'] } })

test.beforeEach(async ({ page }) => {
  await page.emulateMedia({ reducedMotion: 'reduce' })
})

for (const [name, actions] of [
  ['展开分支对话', '.kv-conv-actions'],
  ['展开子话题', '.kv-bot-row-actions'],
]) {
  test(`${name} stays clickable at its original position when actions appear`, async ({ page }) => {
    await page.goto('/scripts/fixtures/sidebar-actions.html')
    const toggle = page.getByRole('button', { name })
    const buttons = page.locator(actions).first()
    for (const width of [200, 320]) {
      await page.setViewportSize({ width, height: 420 })
      await page.mouse.move(1, 400)
      await expect(page.locator('#root')).toHaveCSS('width', `${width}px`)
      await expect(buttons).toHaveCSS('opacity', '0')
      await expect(toggle).toBeVisible()
      const before = await toggle.boundingBox()
      const x = before.x + before.width / 2
      const y = before.y + before.height / 2
      await page.mouse.move(x, y)
      await expect(buttons).toHaveCSS('opacity', '1')
      expect(await toggle.boundingBox()).toEqual(before)
      await page.mouse.click(x, y)
      const expanded = page.getByRole('button', { name: name.replace('展开', '收起') })
      await expect(expanded).toHaveAttribute('aria-expanded', 'true')
      await expanded.click()
    }
    await page.mouse.move(1, 400)
    await expect(buttons).toHaveCSS('opacity', '0')
    const beforeFocus = await toggle.boundingBox()
    await page.keyboard.press('Shift+Tab')
    await expect(buttons).toHaveCSS('opacity', '1')
    expect(await toggle.boundingBox()).toEqual(beforeFocus)
  })
}

test('Bot item count remains a click target while the menu actions are visible', async ({ page }) => {
  await page.setViewportSize({ width: 200, height: 420 })
  await page.goto('/scripts/fixtures/sidebar-actions.html?needsYou')
  const badge = page.getByTitle('有事项等待你拍板')
  await expect(badge).toBeVisible()
  const before = await badge.boundingBox()
  await page.mouse.move(before.x + before.width / 2, before.y + before.height / 2)
  await expect(page.locator('.kv-bot-row-actions')).toHaveCSS('opacity', '1')
  expect(await badge.boundingBox()).toEqual(before)
  await page.mouse.down()
  await page.mouse.up()
  await expect.poll(() => page.evaluate(() => window.openedTab)).toBe('bot_items')
})

test.describe('desktop classic scrollbar and theme transition regressions', () => {
  test('sidebar rows keep symmetric 8px horizontal inset without shifting width when expanding triggers vertical overflow', async ({ page }) => {
    await page.setViewportSize({ width: 980, height: 640 })
    await page.addInitScript(() => {
      const parentId = 'conv-parent'
      const mainRows = Array.from({ length: 5 }, (_, i) => ({
        id: i === 0 ? parentId : `conv-${i}`,
        title: `主对话 ${i + 1}`,
        updated_at: 100 - i,
        provider_id: 'demo',
        model: 'dev-model',
        agent_runtime: { kind: 'external', external_agent_id: 'antigravity' },
        revision: 1,
        created_at: 1,
        messages: [{ id: `m-${i}`, role: 'user', content: '测试', timestamp: 1 }],
      }))
      const forkRows = Array.from({ length: 8 }, (_, i) => ({
        id: `fork-${i}`,
        title: `分支对话 ${i + 1}`,
        updated_at: 50 - i,
        forked_from: { conversation_id: parentId },
        provider_id: 'demo',
        model: 'dev-model',
        agent_runtime: { kind: 'external', external_agent_id: 'antigravity' },
        revision: 1,
        created_at: 1,
        messages: [{ id: `fm-${i}`, role: 'user', content: '分支', timestamp: 1 }],
      }))
      localStorage.setItem('kivio-chat-dev-conversations', JSON.stringify([...mainRows, ...forkRows]))
    })

    await page.goto('/#chat/conv-parent')
    const sidebar = page.locator('.chat-sidebar-shell')
    const scroller = sidebar.locator('.kv-sidebar-groups')
    const activeRow = scroller.locator('.kv-conv-row.is-active')
    const navRow = sidebar.getByRole('button', { name: '任务', exact: true })
    await expect(activeRow).toBeVisible()
    await expect(navRow).toBeVisible()

    const measureGeometry = () =>
      page.evaluate(() => {
        const aside = document.querySelector('.chat-sidebar-shell')
        const groups = document.querySelector('.kv-sidebar-groups')
        const row = document.querySelector('.kv-sidebar-groups .kv-conv-row.is-active')
        const asideRect = aside.getBoundingClientRect()
        const rowRect = row.getBoundingClientRect()
        const sidebarInnerRight = asideRect.left + aside.clientWidth
        return {
          overflowing: groups.scrollHeight > groups.clientHeight,
          leftInset: Math.round(rowRect.left - asideRect.left),
          rightInset: Math.round(sidebarInnerRight - rowRect.right),
          rowWidth: Math.round(rowRect.width),
        }
      })

    const beforeExpand = await measureGeometry()
    expect(beforeExpand.overflowing).toBe(false)

    await activeRow.getByRole('button', { name: '展开分支对话' }).click()
    await scroller.getByRole('button', { name: /展开全部/ }).click()

    await expect.poll(async () => (await measureGeometry()).overflowing).toBe(true)
    const afterExpand = await measureGeometry()
    expect(afterExpand.rowWidth).toBe(beforeExpand.rowWidth)
    expect(beforeExpand.leftInset).toBe(8)
    expect(beforeExpand.rightInset).toBe(8)
    expect(afterExpand.leftInset).toBe(8)
    expect(afterExpand.rightInset).toBe(8)

    const navBox = await navRow.boundingBox()
    const rowBox = await activeRow.boundingBox()
    expect(Math.round(rowBox.x)).toBe(Math.round(navBox.x))
    expect(Math.round(rowBox.width)).toBe(Math.round(navBox.width))
  })

  test('expanding the sidebar keeps titlebar and body borders aligned when theme transitions are ready', async ({ page }) => {
    await page.emulateMedia({ reducedMotion: 'no-preference' })
    await page.setViewportSize({ width: 980, height: 560 })
    await page.goto('/#chat')
    const collapseBtn = page.getByRole('button', { name: '收起侧栏' })
    await expect(collapseBtn).toBeVisible()
    await page.evaluate(() => document.documentElement.classList.add('theme-transitions-ready'))
    await collapseBtn.click()
    const expandBtn = page.getByRole('button', { name: '展开侧栏' })
    await expect(page.locator('.chat-sidebar-shell')).toHaveCSS('opacity', '0')

    const mid = await expandBtn.evaluate(async (button) => {
      const shell = document.querySelector('.chat-sidebar-shell')
      const expanded = new Promise((resolve) => {
        const obs = new MutationObserver(() => {
          if (!shell.classList.contains('is-collapsed')) {
            obs.disconnect()
            resolve()
          }
        })
        obs.observe(shell, { attributes: true, attributeFilter: ['class'] })
      })
      button.click()
      await expanded
      const titleBg = document.querySelector('.chat-titlebar-panel-bg--sidebar')
      const main = document.querySelector('.chat-main-pane')
      void titleBg.offsetWidth
      void shell.offsetWidth
      for (const el of [titleBg, shell]) {
        for (const anim of el.getAnimations()) {
          if (anim.transitionProperty === 'transform' || anim.transitionProperty === 'opacity') {
            anim.pause()
            anim.currentTime = anim.effect.getTiming().duration / 2
          }
        }
      }
      const titleRight = titleBg.getBoundingClientRect().right
      const shellRight = shell.getBoundingClientRect().right
      const mainLeft = main.getBoundingClientRect().left
      for (const el of [titleBg, shell]) {
        for (const anim of el.getAnimations()) anim.finish()
      }
      return {
        titleRight,
        shellRight,
        mainLeft,
        borderDelta: Math.abs(titleRight - shellRight),
        seamGap: Math.abs(mainLeft - shellRight),
      }
    })
    expect(mid.borderDelta).toBeLessThan(0.5)
    expect(mid.seamGap).toBeLessThan(0.5)
  })
})

