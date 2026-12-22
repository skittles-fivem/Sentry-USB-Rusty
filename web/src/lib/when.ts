/** A time of day, with the date in front when it is not today: `18:40`, or `Dec 20, 18:40`. */
export function clockOrDay(ms: number, now = Date.now()): string {
  const then = new Date(ms)
  const today = then.toDateString() === new Date(now).toDateString()
  return then.toLocaleString([], { ...(today ? {} : { month: "short", day: "numeric" }), hour: "2-digit", minute: "2-digit" })
}
