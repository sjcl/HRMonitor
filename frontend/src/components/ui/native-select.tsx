import { ChevronDown } from "lucide-react";
import type { ComponentProps } from "react";
import { cn } from "@/lib/utils";
import { inputClassName } from "./input";

/**
 * A styled native <select>.
 *
 * Kept native on purpose: the timezone list has ~400 grouped options, where
 * the OS picker (especially on phones) beats any custom listbox, and a native
 * control keeps form semantics and label association for free.
 */
export function NativeSelect({
  className,
  children,
  ...props
}: ComponentProps<"select">) {
  return (
    <div className={cn("relative", className)}>
      <select
        data-slot="native-select"
        className={cn(
          inputClassName,
          "appearance-none pr-9 [&>optgroup]:bg-popover [&>option]:bg-popover",
        )}
        {...props}
      >
        {children}
      </select>
      <ChevronDown
        aria-hidden="true"
        className="pointer-events-none absolute top-1/2 right-3 size-4 -translate-y-1/2 text-muted-foreground"
      />
    </div>
  );
}
