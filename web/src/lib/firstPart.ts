/** The first `seconds`, faded out at the very end so the cut does not click. */
export function firstPart(samples: Float32Array, rate: number, seconds: number): Float32Array {
  const length = Math.floor(rate * seconds)
  if (samples.length <= length) return samples
  const part = samples.slice(0, length)
  const fade = Math.min(Math.floor(rate * 0.05), length)
  for (let i = 0; i < fade; i++) part[length - 1 - i] *= i / fade
  return part
}
