import type { RawResponse, RawResponseMeta, RequestContext, RequestNext } from '../contracts/request'
import { t } from '@/i18n'
import { ApiError, normalizeApiResponseError, responseHeader } from './error'

export async function rawPlugin(context: RequestContext, next: RequestNext) {
  const options = context.raw
  if (!options)
    return next()
  context.config = {
    ...context.config,
    responseType: context.stream ? 'stream' : 'arraybuffer',
    validateStatus: () => true,
  }
  const response = await next()
  const meta: RawResponseMeta = {
    status: response.status,
    header: name => responseHeader(response.headers, name),
  }
  const requestId = meta.header('x-request-id')
  if (!context.stream && (response.data as ArrayBuffer).byteLength > options.maximumBytes)
    throw new ApiError(t('common.errors.responseTooLarge'), 502, 'http', requestId)
  if (options.accept(meta)) {
    if (context.stream) {
      const headers = new Headers()
      for (const [name, value] of Object.entries(response.headers)) {
        if (value != null)
          headers.set(name, String(value))
      }
      return {
        ...response,
        data: new Response(response.data as ReadableStream<Uint8Array> | null, {
          status: response.status,
          statusText: response.statusText,
          headers,
        }),
      }
    }
    const body = response.data as ArrayBuffer
    return {
      ...response,
      data: {
        status: response.status,
        contentType: responseHeader(response.headers, 'content-type') ?? 'application/octet-stream',
        body,
      } satisfies RawResponse,
    }
  }

  // 成功状态却不是预期媒体类型时直接中止，错误的流可能永远不会结束。
  if (response.status < 400)
    throw new ApiError(t('common.errors.unsupportedResponse'), response.status, 'http', requestId)
  const body = context.stream
    ? await readErrorBody(response.data as ReadableStream<Uint8Array> | null, options.maximumBytes, requestId)
    : response.data as ArrayBuffer
  throw normalizeApiResponseError({
    ...response,
    data: decodeProblem(body),
  })
}

async function readErrorBody(body: ReadableStream<Uint8Array> | null, maximumBytes: number, requestId?: string) {
  const reader = body?.getReader()
  if (!reader)
    return new ArrayBuffer(0)
  const chunks: Uint8Array[] = []
  let length = 0
  try {
    for (;;) {
      const { done, value } = await reader.read()
      if (done)
        break
      length += value.byteLength
      if (length > maximumBytes)
        throw new ApiError(t('common.errors.responseTooLarge'), 502, 'http', requestId)
      chunks.push(value)
    }
  }
  finally {
    reader.releaseLock()
  }
  const bytes = new Uint8Array(length)
  let offset = 0
  for (const chunk of chunks) {
    bytes.set(chunk, offset)
    offset += chunk.byteLength
  }
  return bytes.buffer
}

function decodeProblem(body: ArrayBuffer): unknown {
  if (body.byteLength === 0)
    return undefined
  try {
    return JSON.parse(new TextDecoder().decode(new Uint8Array(body))) as unknown
  }
  catch {
    return undefined
  }
}
