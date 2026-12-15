export function accountSchedulingValues(
  concurrencyLimit: string,
  perKeyConcurrencyLimit: string,
  weight: string,
) {
  return {
    concurrencyLimit: concurrencyLimit.trim() === ''
      ? null
      : Number(concurrencyLimit),
    perKeyConcurrencyLimit: perKeyConcurrencyLimit.trim() === ''
      ? null
      : Number(perKeyConcurrencyLimit),
    weight: Number(weight),
  }
}

export function concurrencyLimitInput(value: number | null) {
  return value === null
    ? ''
    : String(value)
}
