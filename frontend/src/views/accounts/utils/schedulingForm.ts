export type AccountLimitField = 'concurrencyLimit' | 'rpmLimit'

export function accountSchedulingValues({ concurrencyLimit, rpmLimit, weight }: { concurrencyLimit: string, rpmLimit: string, weight: string }) {
  return {
    concurrencyLimit: concurrencyLimit.trim() === ''
      ? null
      : Number(concurrencyLimit),
    rpmLimit: rpmLimit.trim() === ''
      ? null
      : Number(rpmLimit),
    weight: Number(weight),
  }
}

export function accountLimitInput(value: number | null) {
  return value === null
    ? ''
    : String(value)
}
