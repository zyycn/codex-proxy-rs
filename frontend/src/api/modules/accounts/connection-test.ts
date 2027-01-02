import type * as Contract from '../../generated/admin'
import { adminRoutes } from '../../generated/admin'
import { requestStream } from '../../request'

export async function* testAccountConnection(params: Contract.TestAccountConnectionQuery, signal?: AbortSignal) {
  const response = await requestStream({
    ...adminRoutes.test_account_connection,
    params,
    signal,
    silent: true,
    timeout: 0,
    headers: { Accept: 'text/event-stream' },
    fetchOptions: { cache: 'no-store' },
  }, {
    maximumBytes: 1024 * 1024,
    accept: ({ status, header }) => status === 200 && header('content-type')?.split(';')[0]?.trim().toLowerCase() === 'text/event-stream',
  })
  if (!response.body)
    return

  // 只消费 SSE 的默认消息。测试已开始后不能自动重连，避免重复探测上游。
  const reader = response.body.getReader()
  const decoder = new TextDecoder()
  let pending = ''
  let previousCR = false
  let event = ''
  const data: string[] = []
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done)
        return
      const chunk = decoder.decode(value, { stream: true })
      if (!chunk)
        continue
      // CR、LF、CRLF 都是换行，跨块的 CRLF 不能被误判成事件结束。
      const text = previousCR && chunk.startsWith('\n')
        ? chunk.slice(1)
        : chunk
      previousCR = chunk.endsWith('\r')
      const lines = (pending + text).split(/\r\n?|\n/)
      pending = lines.pop()!
      for (const line of lines) {
        if (!line) {
          if (data.length && (!event || event === 'message'))
            yield data.join('\n')
          event = ''
          data.length = 0
          continue
        }
        const field = /^(data|event)(?:: ?(.*))?$/s.exec(line)
        if (!field)
          continue
        if (field[1] === 'data')
          data.push(field[2] ?? '')
        else
          event = field[2] ?? ''
      }
    }
  }
  finally {
    // 收到终态或数据异常时提前退出，释放尚未结束的响应体。
    void reader.cancel().catch(() => {})
    reader.releaseLock()
  }
}
