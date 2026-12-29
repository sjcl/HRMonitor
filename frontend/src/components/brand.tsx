import { HeartPulse } from "lucide-react";
import type { ReactNode } from "react";
import { APP_NAME } from "@/lib/brand";
import { cn } from "@/lib/utils";

export function Logo({
  className,
  compact = false,
}: {
  className?: string;
  compact?: boolean;
}) {
  return (
    <span
      className={cn(
        "inline-flex items-center gap-2 font-semibold tracking-tight",
        className,
      )}
    >
      <span className="flex size-7 items-center justify-center rounded-lg bg-brand/15 ring-1 ring-brand/30">
        <HeartPulse className="size-4 text-rose-400" aria-hidden="true" />
      </span>
      {!compact && <span>{APP_NAME}</span>}
    </span>
  );
}

/**
 * Decorative ECG trace for the login / invite / 404 cards. Purely visual:
 * hidden from assistive tech, and the draw-in animation is disabled by the
 * global reduced-motion rule.
 */
export function EcgLine({ className }: { className?: string }) {
  return (
    <svg
      viewBox="0 0 320 60"
      fill="none"
      aria-hidden="true"
      className={cn("h-12 w-full", className)}
      preserveAspectRatio="none"
    >
      <defs>
        <linearGradient id="ecg-fade" x1="0" x2="1" y1="0" y2="0">
          <stop offset="0" stopColor="#f43f5e" stopOpacity="0" />
          <stop offset="0.25" stopColor="#f43f5e" stopOpacity="0.9" />
          <stop offset="0.75" stopColor="#fb7185" stopOpacity="0.9" />
          <stop offset="1" stopColor="#fb7185" stopOpacity="0" />
        </linearGradient>
      </defs>
      <path
        d="M0 30 H70 l8 -6 l6 6 H120 l6 -22 l8 44 l7 -30 l5 8 H190 l8 -5 l6 5 H250 l6 -18 l7 34 l6 -22 l4 6 H320"
        stroke="url(#ecg-fade)"
        strokeWidth="2"
        strokeLinecap="round"
        strokeLinejoin="round"
        className="[stroke-dasharray:700] [stroke-dashoffset:700] motion-safe:animate-[ecg-draw_2.4s_ease-out_forwards] motion-reduce:[stroke-dashoffset:0]"
      />
    </svg>
  );
}

/** Page shell for the signed-out / standalone screens (login, invite, 404). */
export function CenterCard({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <div className="relative flex min-h-dvh items-center justify-center overflow-hidden px-4 py-10">
      <div
        aria-hidden="true"
        className="pointer-events-none absolute top-1/2 left-1/2 size-[36rem] -translate-x-1/2 -translate-y-1/2 rounded-full bg-rose-500/[0.07] blur-3xl"
      />
      <div
        className={cn(
          "relative w-full max-w-sm rounded-2xl border bg-card/80 p-8 shadow-2xl shadow-black/40 backdrop-blur",
          className,
        )}
      >
        {children}
      </div>
    </div>
  );
}
