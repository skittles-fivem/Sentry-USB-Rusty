/** What a speed means here: every camera at once is about 35 Mbit/s, one about 6. */
export function speedMeaning(mbps: number): string {
  if (mbps >= 45) return "Good for watching every camera at once."
  if (mbps >= 10) return "Good for watching one camera. Every camera at once may stutter."
  return "Clips may stutter. Move closer to the router, or bring the Pi closer to it."
}
