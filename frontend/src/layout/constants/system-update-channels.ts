import type { SystemUpdateChannel } from '@/api'

export const systemUpdateChannelLabels: Record<SystemUpdateChannel, string> = {
  stable: 'Stable',
  rc: 'RC',
  beta: 'Beta',
  alpha: 'Alpha',
  exp: 'Exp',
}
