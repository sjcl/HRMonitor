import { HeartPulse, Settings, Users } from "lucide-react";
import type { ReactNode } from "react";
import { Link, useLocation } from "react-router";
import { Logo } from "@/components/brand";
import { UserMenu } from "@/components/user-menu";
import type { SelfUser } from "@/lib/api";
import { cn } from "@/lib/utils";

const NAV = [
  {
    to: "/me",
    label: "マイ心拍",
    short: "マイ心拍",
    icon: HeartPulse,
    match: ["/me"],
  },
  {
    to: "/groups",
    label: "共有グループ",
    short: "共有",
    icon: Users,
    match: ["/groups", "/users"],
  },
] as const;

const MOBILE_NAV = [
  ...NAV,
  {
    to: "/settings",
    label: "設定",
    short: "設定",
    icon: Settings,
    match: ["/settings"],
  },
] as const;

/**
 * Authenticated chrome.
 *
 * Desktop: one slim sticky top bar (logo / primary nav / user menu).
 * Mobile: the top bar keeps only logo and avatar, and primary navigation moves
 * to a fixed bottom tab bar within thumb reach.
 */
export function AppShell({
  user,
  children,
}: {
  user: SelfUser;
  children: ReactNode;
}) {
  const { pathname } = useLocation();
  // Other people's pages (/users/:id) are reached from a group, so they
  // light up "共有" rather than "マイ心拍".
  const isUnder = (prefixes: readonly string[]) =>
    prefixes.some((p) => pathname === p || pathname.startsWith(`${p}/`));

  return (
    <div className="min-h-dvh">
      <header className="sticky top-0 z-40 border-b bg-background/75 backdrop-blur-xl supports-[backdrop-filter]:bg-background/60">
        <div className="mx-auto flex h-14 max-w-6xl items-center justify-between gap-4 md:grid md:grid-cols-[1fr_auto_1fr] px-4 sm:px-6">
          <Link
            to="/me"
            className="justify-self-start rounded-md outline-none focus-visible:ring-2 focus-visible:ring-ring"
          >
            <Logo />
          </Link>
          <nav
            aria-label="メイン"
            className="hidden items-center gap-1 md:flex"
          >
            {NAV.map((item) => {
              const active = isUnder(item.match);
              return (
                <Link
                  key={item.to}
                  to={item.to}
                  aria-current={active ? "page" : undefined}
                  className={cn(
                    "relative inline-flex h-9 items-center gap-2 rounded-md px-3 text-sm font-medium transition-colors outline-none focus-visible:ring-2 focus-visible:ring-ring",
                    active
                      ? "bg-white/[0.07] text-foreground"
                      : "text-muted-foreground hover:bg-white/[0.04] hover:text-foreground",
                  )}
                >
                  <item.icon className="size-4" aria-hidden="true" />
                  {item.label}
                </Link>
              );
            })}
          </nav>
          <div className="justify-self-end">
            <UserMenu user={user} />
          </div>
        </div>
      </header>

      <main className="mx-auto max-w-6xl px-4 pt-6 pb-28 sm:px-6 md:pb-12">
        {children}
      </main>

      <nav
        aria-label="メイン"
        className="fixed inset-x-0 bottom-0 z-40 border-t bg-background/85 pb-[env(safe-area-inset-bottom)] backdrop-blur-xl md:hidden"
      >
        <ul className="mx-auto grid max-w-md grid-cols-3">
          {MOBILE_NAV.map((item) => {
            const active = isUnder(item.match);
            return (
              <li key={item.to}>
                <Link
                  to={item.to}
                  aria-current={active ? "page" : undefined}
                  className={cn(
                    "flex h-16 flex-col items-center justify-center gap-1 text-[11px] font-medium transition-colors outline-none focus-visible:bg-white/5",
                    active ? "text-foreground" : "text-subtle-foreground",
                  )}
                >
                  <span
                    className={cn(
                      "flex h-7 w-12 items-center justify-center rounded-full transition-colors",
                      active && "bg-brand/15 text-rose-300",
                    )}
                  >
                    <item.icon className="size-5" aria-hidden="true" />
                  </span>
                  {item.short}
                </Link>
              </li>
            );
          })}
        </ul>
      </nav>
    </div>
  );
}
