import { ChevronDown, LogOut, Settings } from "lucide-react";
import { Link } from "react-router";
import { toast } from "sonner";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuLabel,
  DropdownMenuSeparator,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { UserAvatar } from "@/components/user-avatar";
import type { SelfUser } from "@/lib/api";
import { useLogout } from "@/lib/auth";

export function UserMenu({ user }: { user: SelfUser }) {
  const logout = useLogout();

  return (
    <DropdownMenu>
      <DropdownMenuTrigger
        aria-label="ユーザーメニュー"
        className="flex items-center gap-2 rounded-full py-1 pr-2 pl-1 text-sm text-muted-foreground transition-colors outline-none hover:bg-accent hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring data-[state=open]:bg-accent"
      >
        <UserAvatar src={user.avatar_url} name={user.display_name} size="md" />
        <span className="hidden max-w-[10rem] truncate sm:inline">
          {user.display_name}
        </span>
        <ChevronDown className="hidden size-3.5 sm:block" aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="end">
        <DropdownMenuLabel className="flex items-center gap-2.5">
          <UserAvatar
            src={user.avatar_url}
            name={user.display_name}
            size="lg"
          />
          <span className="min-w-0">
            <span className="block truncate font-medium">
              {user.display_name}
            </span>
            <span className="block truncate text-xs text-muted-foreground">
              {user.timezone}
            </span>
          </span>
        </DropdownMenuLabel>
        <DropdownMenuSeparator />
        <DropdownMenuItem asChild>
          <Link to="/settings">
            <Settings />
            設定
          </Link>
        </DropdownMenuItem>
        <DropdownMenuSeparator />
        <DropdownMenuItem
          variant="destructive"
          disabled={logout.isPending}
          onSelect={() =>
            logout.mutate(undefined, {
              // The server could not revoke the session, so the user is
              // still signed in however the UI looks. Say so; they can retry.
              onError: () =>
                toast.error("ログアウトできませんでした。再試行してください。"),
            })
          }
        >
          <LogOut />
          {logout.isPending ? "ログアウト中..." : "ログアウト"}
        </DropdownMenuItem>
      </DropdownMenuContent>
    </DropdownMenu>
  );
}
