import { Loader2, LogOut } from "lucide-react";
import { toast } from "sonner";
import { useConfirm } from "@/components/confirm-dialog";
import { Button } from "@/components/ui/button";
import { LogoutAllReauthRequiredError, useLogoutAll } from "@/lib/auth";

/**
 * "Log out everywhere": ends every session of this account, this browser's
 * included, and closes their live connections. For a shared computer left
 * signed in, or a lost device.
 */
export function LogoutAll() {
  const confirm = useConfirm();
  const logoutAll = useLogoutAll();

  const run = async () => {
    const ok = await confirm({
      title: "すべての端末からログアウトしますか？",
      description:
        "このブラウザを含む、ログイン中のすべての端末でログアウトされます。再び利用するには、各端末で Discord からログインし直す必要があります。",
      confirmLabel: "すべての端末からログアウト",
      destructive: true,
    });
    if (!ok) return;
    logoutAll.mutate(undefined, {
      // The server could not end the sessions, so they are all still live.
      // Say so; the user can retry.
      // (A 401 is handled by the hook: it goes to the login page with an
      // explanation that nothing was logged out.)
      onError: (e) => {
        if (e instanceof LogoutAllReauthRequiredError) return;
        toast.error("ログアウトできませんでした。再試行してください。");
      },
    });
  };

  return (
    <div className="flex flex-col gap-3 sm:flex-row sm:items-center sm:justify-between">
      <p className="text-sm text-muted-foreground">
        共有 PC
        でログアウトし忘れた場合や、端末を紛失した場合に使用してください。
      </p>
      <Button
        variant="destructive-outline"
        className="shrink-0"
        onClick={() => void run()}
        disabled={logoutAll.isPending}
      >
        {logoutAll.isPending ? (
          <Loader2 className="animate-spin" aria-hidden="true" />
        ) : (
          <LogOut aria-hidden="true" />
        )}
        {logoutAll.isPending ? "ログアウト中..." : "すべての端末からログアウト"}
      </Button>
    </div>
  );
}
