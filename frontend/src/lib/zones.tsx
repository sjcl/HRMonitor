/**
 * Heart-rate zones, the one rule every view uses to colour a BPM.
 *
 * Fixed thresholds rather than %HRmax: the app knows nothing about the user's
 * age or resting rate. Each user may rename the four zones and move the three
 * boundaries (`heart_rate_zones` on the user); a reading is always coloured by
 * the settings of the person it belongs to. Colours stay tied to the position
 * (low → high), not to the name.
 */
import { createContext, type ReactNode, useContext, useMemo } from "react";
import type { HeartRateZoneSettings } from "./api";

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

export const ZONE_FLOOR = 0;
export const ZONE_CEILING = 260;

/** Same limits as the API (api-backend `validation.rs`). */
export const MIN_ZONE_THRESHOLD = 30;
export const MAX_ZONE_THRESHOLD = 250;
export const MAX_ZONE_LABEL_CHARS = 16;

export const DEFAULT_ZONE_SETTINGS: HeartRateZoneSettings = {
  labels: ["安静", "通常", "有酸素", "高強度"],
  thresholds: [80, 110, 150],
};

const STYLES: readonly Pick<Zone, "id" | "color" | "text" | "soft">[] = [
  {
    id: "rest",
    color: "#34d399",
    text: "text-zone-rest",
    soft: "bg-zone-rest/10 border-zone-rest/25",
  },
  {
    id: "normal",
    color: "#fb7185",
    text: "text-zone-normal",
    soft: "bg-zone-normal/10 border-zone-normal/25",
  },
  {
    id: "aerobic",
    color: "#fbbf24",
    text: "text-zone-aerobic",
    soft: "bg-zone-aerobic/10 border-zone-aerobic/25",
  },
  {
    id: "peak",
    color: "#ef4444",
    text: "text-zone-peak",
    soft: "bg-zone-peak/10 border-zone-peak/25",
  },
];

/** The four zones for a user's settings (`null` / absent = defaults). */
export function buildZones(
  settings?: HeartRateZoneSettings | null,
): readonly Zone[] {
  const s = settings ?? DEFAULT_ZONE_SETTINGS;
  const bounds = [ZONE_FLOOR, ...s.thresholds, ZONE_CEILING];
  return STYLES.map((style, i) => ({
    ...style,
    label: s.labels[i],
    min: bounds[i],
    max: bounds[i + 1],
  }));
}

export const ZONES: readonly Zone[] = buildZones(null);

export function zoneFor(bpm: number, zones: readonly Zone[] = ZONES): Zone {
  return (
    zones.find((z) => bpm >= z.min && bpm < z.max) ?? zones[zones.length - 1]
  );
}

/**
 * Problems with an edited setting, in Japanese, or `null` when it is valid.
 * Mirrors the API's checks so the form can explain before it submits.
 */
export function validateZoneSettings(s: HeartRateZoneSettings): string | null {
  for (const label of s.labels) {
    const t = label.trim();
    if (!t) return "ゾーン名を入力してください。";
    if ([...t].length > MAX_ZONE_LABEL_CHARS)
      return `ゾーン名は ${MAX_ZONE_LABEL_CHARS} 文字以内にしてください。`;
  }
  for (const t of s.thresholds) {
    if (
      !Number.isInteger(t) ||
      t < MIN_ZONE_THRESHOLD ||
      t > MAX_ZONE_THRESHOLD
    )
      return `しきい値は ${MIN_ZONE_THRESHOLD}〜${MAX_ZONE_THRESHOLD} の整数にしてください。`;
  }
  const [a, b, c] = s.thresholds;
  if (!(a < b && b < c)) return "しきい値は低い順に大きくしてください。";
  return null;
}

const ZonesContext = createContext<readonly Zone[]>(ZONES);

/**
 * Whose zones the charts and cards below use. Wrap each person's views in
 * the provider with that person's settings.
 */
export function ZonesProvider({
  settings,
  children,
}: {
  settings: HeartRateZoneSettings | null | undefined;
  children: ReactNode;
}) {
  const key = settings
    ? `${settings.labels.join("\u0000")}|${settings.thresholds.join(",")}`
    : "";
  // biome-ignore lint/correctness/useExhaustiveDependencies: keyed on content so a refetch with equal settings keeps the same array
  const zones = useMemo(() => buildZones(settings), [key]);
  return (
    <ZonesContext.Provider value={zones}>{children}</ZonesContext.Provider>
  );
}

export function useZones(): readonly Zone[] {
  return useContext(ZonesContext);
}

/** Colour for a stale / unknown reading. */
export const STALE_COLOR = "#71717a";
