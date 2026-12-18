import { useMemo } from "react";
import { NativeSelect } from "@/components/ui/native-select";

const timezones =
  typeof Intl !== "undefined" && Intl.supportedValuesOf
    ? Intl.supportedValuesOf("timeZone")
    : [];

function groupByRegion(tzList: string[]) {
  const groups: Record<string, string[]> = {};
  for (const tz of tzList) {
    const slash = tz.indexOf("/");
    const region = slash > 0 ? tz.slice(0, slash) : "Other";
    groups[region] ??= [];
    groups[region].push(tz);
  }
  return groups;
}

export function TimezoneSelect({
  id,
  value,
  onChange,
  className,
}: {
  id?: string;
  value: string;
  onChange: (tz: string) => void;
  className?: string;
}) {
  const grouped = useMemo(() => groupByRegion(timezones), []);

  return (
    <NativeSelect
      id={id}
      value={value}
      onChange={(e) => onChange(e.target.value)}
      className={className}
    >
      {Object.entries(grouped).map(([region, tzs]) => (
        <optgroup key={region} label={region}>
          {tzs.map((tz) => (
            <option key={tz} value={tz}>
              {tz.replace(/_/g, " ")}
            </option>
          ))}
        </optgroup>
      ))}
    </NativeSelect>
  );
}

export function getBrowserTimezone() {
  return Intl.DateTimeFormat().resolvedOptions().timeZone;
}
