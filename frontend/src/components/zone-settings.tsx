import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { HeartPulse, Loader2 } from "lucide-react";
import { useEffect, useId, useState } from "react";
import { toast } from "sonner";
import { SettingsCard } from "@/components/settings-card";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { getSelfUser, type HeartRateZoneSettings, updateUser } from "@/lib/api";
import { CURRENT_USER_KEY } from "@/lib/auth";
import {
  buildZones,
  DEFAULT_ZONE_SETTINGS,
  MAX_ZONE_LABEL_CHARS,
  MAX_ZONE_THRESHOLD,
  MIN_ZONE_THRESHOLD,
  validateZoneSettings,
  ZONE_CEILING,
} from "@/lib/zones";

/** Form state: thresholds stay strings so a field can be empty while typing. */
interface Draft {
  labels: [string, string, string, string];
  thresholds: [string, string, string];
}

function toDraft(s: HeartRateZoneSettings | null | undefined): Draft {
  const v = s ?? DEFAULT_ZONE_SETTINGS;
  return {
    labels: [...v.labels],
    thresholds: v.thresholds.map(String) as Draft["thresholds"],
  };
}

function fromDraft(d: Draft): HeartRateZoneSettings {
  return {
    labels: d.labels.map((l) => l.trim()) as HeartRateZoneSettings["labels"],
    thresholds: d.thresholds.map((t) =>
      t.trim() === "" ? Number.NaN : Number(t),
    ) as HeartRateZoneSettings["thresholds"],
  };
}

function sameSettings(a: HeartRateZoneSettings, b: HeartRateZoneSettings) {
  return (
    a.labels.every((l, i) => l === b.labels[i]) &&
    a.thresholds.every((t, i) => t === b.thresholds[i])
  );
}

/**
 * Names and boundaries of the four heart-rate zones. Saved on the user, so
 * everyone viewing this person's heart rate sees it coloured the same way.
 */
export function ZoneSettings() {
  const queryClient = useQueryClient();
  const idPrefix = useId();
  const { data: user } = useQuery({
    queryKey: ["self-user"],
    queryFn: () => getSelfUser(),
  });

  const [draft, setDraft] = useState<Draft>(() => toDraft(null));
  // Reset the draft only when the saved zones themselves change (by
  // content): the profile section saves through the same query, and its
  // refetch must not wipe an unsaved edit here.
  const savedKey = user ? JSON.stringify(user.heart_rate_zones) : undefined;
  useEffect(() => {
    if (savedKey !== undefined) setDraft(toDraft(JSON.parse(savedKey)));
  }, [savedKey]);

  const mutation = useMutation({
    mutationFn: (zones: HeartRateZoneSettings | null) =>
      updateUser({ heart_rate_zones: zones }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["self-user"] });
      queryClient.invalidateQueries({ queryKey: CURRENT_USER_KEY });
      // Own detail page and every group tile show the zones too.
      queryClient.invalidateQueries({ queryKey: ["heart-rate-profile"] });
      queryClient.invalidateQueries({ queryKey: ["group"] });
      toast.success("心拍ゾーンを保存しました");
    },
    onError: (e) =>
      toast.error("保存できませんでした", { description: e.message }),
  });

  const edited = fromDraft(draft);
  const error = validateZoneSettings(edited);
  const saved = user?.heart_rate_zones ?? DEFAULT_ZONE_SETTINGS;
  const hasChanges = !!user && (error !== null || !sameSettings(edited, saved));
  const isDefault = !error && sameSettings(edited, DEFAULT_ZONE_SETTINGS);
  // Preview what is typed; fall back to the saved zones while it is invalid.
  const preview = buildZones(error ? saved : edited);

  // Defaults are stored as "unset", so a later change of the built-in
  // defaults reaches users who never customised.
  const save = () => {
    if (error) return;
    mutation.mutate(isDefault ? null : edited);
  };

  const setLabel = (i: number, v: string) =>
    setDraft((d) => {
      const labels = [...d.labels] as Draft["labels"];
      labels[i] = v;
      return { ...d, labels };
    });
  const setThreshold = (i: number, v: string) =>
    setDraft((d) => {
      const thresholds = [...d.thresholds] as Draft["thresholds"];
      thresholds[i] = v;
      return { ...d, thresholds };
    });

  return (
    <SettingsCard
      id="zones"
      icon={<HeartPulse />}
      title="心拍ゾーン"
      description="4 つのゾーンの名前と境界の心拍数を設定します。あなたの心拍を見る人にも、この設定で色分けして表示されます。"
      footer={
        <>
          {!isDefault && (
            <Button
              variant="ghost"
              onClick={() => setDraft(toDraft(DEFAULT_ZONE_SETTINGS))}
            >
              既定値に戻す
            </Button>
          )}
          {hasChanges && (
            <Button
              variant="ghost"
              onClick={() => setDraft(toDraft(user?.heart_rate_zones))}
            >
              元に戻す
            </Button>
          )}
          <Button
            onClick={save}
            disabled={!hasChanges || !!error || mutation.isPending}
          >
            {mutation.isPending && (
              <Loader2 className="animate-spin" aria-hidden="true" />
            )}
            {mutation.isPending ? "保存中..." : "保存"}
          </Button>
        </>
      }
    >
      {!user ? (
        <div className="space-y-3">
          {[0, 1, 2, 3].map((i) => (
            <Skeleton key={i} className="h-9 w-full" />
          ))}
        </div>
      ) : (
        <form
          className="grid gap-4"
          onSubmit={(e) => {
            e.preventDefault();
            if (hasChanges) save();
          }}
        >
          <div className="grid grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-3 gap-y-2.5">
            <span aria-hidden="true" />
            <span className="text-xs text-muted-foreground">名前</span>
            <span className="text-xs text-muted-foreground">範囲 (BPM)</span>
            {preview.map((z, i) => {
              const labelId = `${idPrefix}-label-${i}`;
              const minId = `${idPrefix}-min-${i}`;
              return (
                <div key={z.id} className="contents">
                  <span
                    aria-hidden="true"
                    className="size-3 rounded-full"
                    style={{ backgroundColor: z.color }}
                  />
                  <Input
                    id={labelId}
                    aria-label={`ゾーン ${i + 1} の名前`}
                    value={draft.labels[i]}
                    onChange={(e) => setLabel(i, e.target.value)}
                    maxLength={MAX_ZONE_LABEL_CHARS}
                    aria-invalid={
                      !draft.labels[i].trim() ||
                      [...draft.labels[i].trim()].length >
                        MAX_ZONE_LABEL_CHARS ||
                      undefined
                    }
                  />
                  <div className="flex items-center gap-1.5 text-sm tabular-nums text-muted-foreground">
                    {i === 0 ? (
                      <span className="w-20 text-right">0</span>
                    ) : (
                      <Input
                        id={minId}
                        aria-label={`ゾーン ${i + 1} の下限 (BPM)`}
                        type="number"
                        inputMode="numeric"
                        min={MIN_ZONE_THRESHOLD}
                        max={MAX_ZONE_THRESHOLD}
                        step={1}
                        className="w-20 text-right tabular-nums"
                        value={draft.thresholds[i - 1]}
                        onChange={(e) => setThreshold(i - 1, e.target.value)}
                      />
                    )}
                    <span aria-hidden="true">〜</span>
                    <span className="w-12">
                      {z.max >= ZONE_CEILING ? "" : `${z.max - 1}`}
                    </span>
                  </div>
                </div>
              );
            })}
          </div>

          <ZonePreview zones={preview} />

          <p
            className={
              error
                ? "text-xs text-destructive"
                : "text-xs text-muted-foreground"
            }
            role={error ? "alert" : undefined}
          >
            {error ??
              `境界は ${MIN_ZONE_THRESHOLD}〜${MAX_ZONE_THRESHOLD} BPM の整数で、上から順に大きくしてください。色は並び順に固定です。`}
          </p>
        </form>
      )}
    </SettingsCard>
  );
}

function ZonePreview({ zones }: { zones: ReturnType<typeof buildZones> }) {
  const lo = Math.min(40, zones[1].min - 10);
  const hi = Math.max(190, zones[3].min + 10);
  return (
    <div aria-hidden="true">
      <div className="flex h-1.5 gap-0.5">
        {zones.map((z) => (
          <div
            key={z.id}
            className="h-full rounded-full"
            style={{
              flexGrow: Math.max(0, Math.min(z.max, hi) - Math.max(z.min, lo)),
              backgroundColor: z.color,
              opacity: 0.5,
            }}
          />
        ))}
      </div>
      <div className="mt-1.5 flex text-[10px] text-subtle-foreground">
        {zones.map((z) => (
          <span
            key={z.id}
            className="truncate"
            style={{
              flexGrow: Math.max(0, Math.min(z.max, hi) - Math.max(z.min, lo)),
              flexBasis: 0,
            }}
          >
            {z.label}
          </span>
        ))}
      </div>
    </div>
  );
}
