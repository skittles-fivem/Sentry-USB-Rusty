import { useEffect, useRef, useState } from "react"

interface BarItem {
  label: string
  value: number
  color?: string
  subLabel?: string
}

interface BarChartProps {
  data: BarItem[]
  maxValue?: number
  height?: number
  showValues?: boolean
  formatValue?: (v: number) => string
  className?: string
  onBarClick?: (index: number) => void
}

export default function BarChart({
  data,
  maxValue: maxValueProp,
  height = 140,
  showValues = true,
  formatValue = (v) => `${v}`,
  className = "",
  onBarClick,
}: BarChartProps) {
  const [hovered, setHovered] = useState<number | null>(null)
  // Draw in real pixels so the 9-10px labels stay readable on a phone
  // instead of being scaled down with a fixed 600-unit viewBox.
  const boxRef = useRef<HTMLDivElement>(null)
  const [boxWidth, setBoxWidth] = useState(0)
  useEffect(() => {
    const el = boxRef.current
    if (!el) return
    const update = () => setBoxWidth(el.clientWidth)
    update()
    if (typeof ResizeObserver === "undefined") return
    const ro = new ResizeObserver(update)
    ro.observe(el)
    return () => ro.disconnect()
  }, [])
  const maxValue = maxValueProp ?? Math.max(...data.map((d) => d.value), 1)
  const hasSub = data.some((d) => d.subLabel)
  const labelHeight = hasSub ? 30 : 24
  const valueHeight = showValues ? 18 : 0
  const chartHeight = height - labelHeight - valueHeight

  if (!data.length) return null

  const vbWidth = boxWidth > 0 ? boxWidth : 600
  const barSlot = vbWidth / data.length
  const scaledPad = Math.min(barSlot * 0.1, 8)

  return (
    <div ref={boxRef} className={className}>
      <svg width="100%" height={height} viewBox={`0 0 ${vbWidth} ${height}`}>
        {data.map((item, i) => {
          const barH = maxValue > 0 ? (item.value / maxValue) * chartHeight : 0
          const x = i * barSlot + scaledPad
          const w = barSlot - scaledPad * 2
          const y = valueHeight + chartHeight - barH
          const color = item.color || "var(--color-accent)"
          const isHovered = hovered === i

          return (
            <g
              key={i}
              onMouseEnter={() => setHovered(i)}
              onMouseLeave={() => setHovered(null)}
              onClick={() => onBarClick?.(i)}
              className="cursor-pointer"
            >
              <rect
                x={x}
                y={y}
                width={w}
                height={Math.max(barH, item.value > 0 ? 2 : 0)}
                rx={4}
                style={{ fill: color }}
                opacity={isHovered ? 1 : 0.85}
                className="transition-opacity duration-200"
              />

              {showValues && item.value > 0 && (
                <text
                  x={x + w / 2}
                  y={y - 4}
                  textAnchor="middle"
                  fill={isHovered ? "#e2e8f0" : "#94a3b8"}
                  fontSize="10"
                  fontWeight="600"
                  fontFamily="Inter, system-ui, sans-serif"
                >
                  {formatValue(item.value)}
                </text>
              )}

              <text
                x={x + w / 2}
                y={height - 4}
                textAnchor="middle"
                fill={isHovered ? "#e2e8f0" : "#64748b"}
                fontSize="10"
                fontFamily="Inter, system-ui, sans-serif"
              >
                {item.label}
              </text>

              {item.subLabel && (
                <text
                  x={x + w / 2}
                  y={height - 17}
                  textAnchor="middle"
                  fill="#ef4444"
                  fontSize="9"
                  fontWeight="600"
                  fontFamily="Inter, system-ui, sans-serif"
                >
                  {item.subLabel}
                </text>
              )}
            </g>
          )
        })}
      </svg>
    </div>
  )
}
