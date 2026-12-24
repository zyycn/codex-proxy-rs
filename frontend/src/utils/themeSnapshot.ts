// 快照只需滚动区域内的单元格。先读完布局，再固定屏外行的实际高度，避免滚动位置变化。
function prepareTableRows() {
  const rows: { row: HTMLTableRowElement, height: number }[] = []
  for (const body of document.querySelectorAll<HTMLTableSectionElement>('tbody.z-table__body')) {
    const wrap = body.closest<HTMLElement>('.z-scrollbar__wrap')
    if (!wrap || wrap.scrollHeight <= wrap.clientHeight || body.querySelector('td[rowspan]'))
      continue

    const viewport = wrap.getBoundingClientRect()
    for (const row of body.rows) {
      if (!row.classList.contains('z-table__row') || row.style.height || row.contains(document.activeElement))
        continue
      const rect = row.getBoundingClientRect()
      if (rect.height && (rect.bottom <= viewport.top || rect.top >= viewport.bottom))
        rows.push({ row, height: rect.height })
    }
  }

  for (const { row, height } of rows) {
    row.style.height = `${height}px`
    row.classList.add('theme-snapshot-placeholder')
  }
  return rows
}

export function prepareThemeSnapshot() {
  const rows = prepareTableRows()
  const root = document.documentElement
  root.classList.add('theme-snapshot')
  let frame: number | undefined

  function restoreRows(count: number) {
    for (const { row } of rows.splice(0, count)) {
      row.style.removeProperty('height')
      row.classList.remove('theme-snapshot-placeholder')
    }
  }

  // 利用圆形动画播放的时间分批恢复屏外内容，避免在最后一帧集中布局整张表。
  function restoreBatch() {
    restoreRows(8)
    if (rows.length)
      frame = requestAnimationFrame(restoreBatch)
  }

  return {
    resume() {
      frame = requestAnimationFrame(() => {
        root.classList.remove('theme-snapshot')
        if (rows.length)
          frame = requestAnimationFrame(restoreBatch)
      })
    },
    finish() {
      if (frame !== undefined)
        cancelAnimationFrame(frame)
      root.classList.remove('theme-snapshot')
      restoreRows(rows.length)
    },
  }
}
