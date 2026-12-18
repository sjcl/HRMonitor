/**
 * Heart-rate zones, the one rule every view uses to colour a BPM.
 *
 * Fixed thresholds rather than %HRmax: the app knows nothing about the user's
 * age or resting rate, and a stable, explainable band ("110 を超えたら有酸素")
 * reads better on a shared screen than a personalised one nobody configured.
 */
export type ZoneId = "rest" | "normal" | "aerobic" | "peak";

export interface Zone {
  id: ZoneId;
  label: string;
  /** Inclusive lower bound in BPM. */
  min: number;
  /** Exclusive upper bound in BPM. */
  max: number;
  /** Hex, for SVG (Recharts) where CSS variables are awkward. */
  color: string;
  /** Tailwind classes for text / soft background / ring. */
  text: string;
  soft: string;
}

export const ZONES: readonly Zone[] = [
  {
    id: "rest",
    label: "安静",
    min: 0,
    max: 80,
    color: "#34d399",
    text: "text-zone-rest",
    soft: "bg-zone-rest/10 border-zone-rest/25",
  },
  {
    id: "normal",
    label: "通常",
    min: 80,
    max: 110,
    color: "#fb7185",
    text: "text-zone-normal",
    soft: "bg-zone-normal/10 border-zone-normal/25",
  },
  {
    id: "aerobic",
    label: "有酸素",
    min: 110,
    max: 150,
    color: "#fbbf24",
    text: "text-zone-aerobic",
    soft: "bg-zone-aerobic/10 border-zone-aerobic/25",
  },
  {
    id: "peak",
    label: "高強度",
    min: 150,
    max: 260,
    color: "#ef4444",
    text: "text-zone-peak",
    soft: "bg-zone-peak/10 border-zone-peak/25",
  },
] as const;

export function zoneFor(bpm: number): Zone {
  return (
    ZONES.find((z) => bpm >= z.min && bpm < z.max) ?? ZONES[ZONES.length - 1]
  );
}

/** Colour for a stale / unknown reading. */
export const STALE_COLOR = "#71717a";
