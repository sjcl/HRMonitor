import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";

export const inputClassName =
  "h-9 w-full min-w-0 rounded-md border border-input bg-white/[0.03] px-3 py-1 text-sm text-foreground shadow-xs transition-[border-color,box-shadow] outline-none placeholder:text-subtle-foreground focus-visible:border-rose-400/50 focus-visible:ring-2 focus-visible:ring-ring/40 disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-destructive";

export function Input({ className, type, ...props }: ComponentProps<"input">) {
  return (
    <input
      type={type}
      data-slot="input"
      className={cn(inputClassName, className)}
      {...props}
    />
  );
}
