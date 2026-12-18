import type { ReactNode } from "react";
import { cn } from "@/lib/utils";

/** Title row at the top of a page: title + optional subtitle, actions on the right. */
export function PageHeader({
  title,
  description,
  actions,
  leading,
  className,
}: {
  title: ReactNode;
  description?: ReactNode;
  actions?: ReactNode;
  leading?: ReactNode;
  className?: string;
}) {
  return (
    <div
      className={cn(
        "mb-6 flex flex-wrap items-center gap-x-4 gap-y-3",
        className,
      )}
    >
      {leading}
      <div className="min-w-[min(100%,16rem)] flex-1">
        <h1 className="truncate text-xl font-semibold tracking-tight sm:text-2xl">
          {title}
        </h1>
        {description && (
          <div className="mt-1 text-sm text-muted-foreground">
            {description}
          </div>
        )}
      </div>
      {actions && (
        <div className="flex flex-wrap items-center gap-2">{actions}</div>
      )}
    </div>
  );
}

/** Centered placeholder for "nothing here yet" and error states. */
export function EmptyState({
  icon,
  title,
  description,
  action,
  className,
  tone = "default",
}: {
  icon?: ReactNode;
  title: ReactNode;
  description?: ReactNode;
  action?: ReactNode;
  className?: string;
  tone?: "default" | "error";
}) {
  return (
    <div
      className={cn(
        "flex flex-col items-center justify-center gap-3 px-6 py-12 text-center",
        className,
      )}
    >
      {icon && (
        <div
          className={cn(
            "flex size-11 items-center justify-center rounded-full border [&_svg]:size-5",
            tone === "error"
              ? "border-red-400/20 bg-red-400/10 text-red-300"
              : "bg-white/[0.04] text-muted-foreground",
          )}
        >
          {icon}
        </div>
      )}
      <div className="space-y-1">
        <p className="font-medium">{title}</p>
        {description && (
          <div className="max-w-sm text-sm text-muted-foreground">
            {description}
          </div>
        )}
      </div>
      {action}
    </div>
  );
}

/** Small uppercase-ish section label used inside cards and drawers. */
export function SectionLabel({
  children,
  className,
}: {
  children: ReactNode;
  className?: string;
}) {
  return (
    <h3
      className={cn(
        "mb-3 text-xs font-medium tracking-wide text-subtle-foreground",
        className,
      )}
    >
      {children}
    </h3>
  );
}
