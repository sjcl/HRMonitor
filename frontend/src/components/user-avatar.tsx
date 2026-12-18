import { Avatar, AvatarFallback, AvatarImage } from "@/components/ui/avatar";
import { cn } from "@/lib/utils";

const sizeClasses = {
  xs: "size-5 text-[10px]",
  sm: "size-6 text-xs",
  md: "size-8 text-sm",
  lg: "size-10 text-base",
  xl: "size-9 text-sm",
  "2xl": "size-14 text-xl",
} as const;

export type AvatarSize = keyof typeof sizeClasses;

/**
 * Discord avatar with an initial as fallback. Radix shows the fallback until
 * the image loads and keeps it if the image fails (an expired CDN URL), so a
 * broken-image icon never shows.
 */
export function UserAvatar({
  src,
  name,
  size = "sm",
  className,
}: {
  src: string | null | undefined;
  name: string;
  size?: AvatarSize;
  className?: string;
}) {
  const initial = name.charAt(0).toUpperCase() || "?";
  return (
    <Avatar className={cn(sizeClasses[size], className)}>
      {src && <AvatarImage src={src} alt={name} />}
      <AvatarFallback delayMs={src ? 300 : 0}>{initial}</AvatarFallback>
    </Avatar>
  );
}

/**
 * Overlapping avatars in at most `max` slots. When everyone fits, every slot
 * is a face; otherwise the last slot becomes "+N" for the people not shown.
 */
export function AvatarStack({
  people,
  total,
  max = 4,
  size = "md",
}: {
  people: Array<{
    user_id: string;
    display_name: string;
    avatar_url: string | null;
  }>;
  total?: number;
  max?: number;
  size?: AvatarSize;
}) {
  const count = total ?? people.length;
  const shown = people.slice(0, count <= max ? max : max - 1);
  const rest = count - shown.length;
  return (
    <div className="flex items-center -space-x-2">
      {shown.map((p) => (
        <UserAvatar
          key={p.user_id}
          src={p.avatar_url}
          name={p.display_name}
          size={size}
          className="ring-2 ring-card"
        />
      ))}
      {rest > 0 && (
        <span
          className={cn(
            sizeClasses[size],
            "relative flex shrink-0 items-center justify-center rounded-full bg-zinc-800 font-medium text-zinc-300 tabular-nums ring-2 ring-card",
          )}
        >
          +{rest}
        </span>
      )}
    </div>
  );
}
