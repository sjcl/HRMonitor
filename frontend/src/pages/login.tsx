import { useEffect } from "react";
import { Navigate, useSearchParams } from "react-router";
import { CenterCard, EcgLine, Logo } from "../components/brand";
import { Button } from "../components/ui/button";
import {
  LOGOUT_ALL_INCOMPLETE,
  startDiscordLogin,
  useCurrentUser,
} from "../lib/auth";
import { APP_NAME, pageTitle } from "../lib/brand";

/**
 * Only same-origin absolute paths are handed back to the server.
 *
 * The server validates `return_to` again — this check just avoids sending it
 * something it will only discard.
 */
function safeReturnTo(raw: string | null): string | undefined {
  if (!raw) return undefined;
  if (!raw.startsWith("/") || raw.startsWith("//") || raw.includes("\\")) {
    return undefined;
  }
  return raw;
}

export function LoginPage() {
  const [searchParams] = useSearchParams();
  const returnTo = safeReturnTo(searchParams.get("return_to"));
  const error = searchParams.get("error");
  const { data: user, isPending } = useCurrentUser();

  useEffect(() => {
    document.title = pageTitle("ログイン");
  }, []);

  // Already signed in — nothing to do here.
  if (!isPending && user) return <Navigate to={returnTo ?? "/me"} replace />;

  return (
    <CenterCard>
      <div className="flex flex-col items-center text-center">
        <Logo compact className="[&>span]:size-11 [&_svg]:size-6" />
        <h1 className="mt-5 text-2xl font-semibold tracking-tight">
          {APP_NAME}
        </h1>
        <p className="mt-1.5 text-sm text-muted-foreground">
          心拍数をリアルタイムに記録・共有
        </p>
        <EcgLine className="mt-6" />
      </div>

      {error && (
        <p
          role="alert"
          className="mt-6 rounded-lg border border-red-400/20 bg-red-400/[0.06] px-3 py-2 text-center text-sm text-red-300"
        >
          {loginErrorMessage(error)}
        </p>
      )}

      <Button
        size="lg"
        onClick={() => startDiscordLogin(returnTo)}
        className="mt-6 w-full bg-[#5865F2] text-white hover:bg-[#4752C4]"
      >
        <svg
          width="20"
          height="20"
          viewBox="0 0 24 24"
          fill="currentColor"
          aria-hidden="true"
          className="size-5"
        >
          <path d="M20.317 4.37a19.791 19.791 0 0 0-4.885-1.515.074.074 0 0 0-.079.037c-.21.375-.444.864-.608 1.25a18.27 18.27 0 0 0-5.487 0 12.64 12.64 0 0 0-.617-1.25.077.077 0 0 0-.079-.037A19.736 19.736 0 0 0 3.677 4.37a.07.07 0 0 0-.032.027C.533 9.046-.32 13.58.099 18.057a.082.082 0 0 0 .031.057 19.9 19.9 0 0 0 5.993 3.03.078.078 0 0 0 .084-.028 14.09 14.09 0 0 0 1.226-1.994.076.076 0 0 0-.041-.106 13.107 13.107 0 0 1-1.872-.892.077.077 0 0 1-.008-.128 10.2 10.2 0 0 0 .372-.292.074.074 0 0 1 .077-.01c3.928 1.793 8.18 1.793 12.062 0a.074.074 0 0 1 .078.01c.12.098.246.198.373.292a.077.077 0 0 1-.006.127 12.299 12.299 0 0 1-1.873.892.077.077 0 0 0-.041.107c.36.698.772 1.362 1.225 1.993a.076.076 0 0 0 .084.028 19.839 19.839 0 0 0 6.002-3.03.077.077 0 0 0 .032-.054c.5-5.177-.838-9.674-3.549-13.66a.061.061 0 0 0-.031-.03zM8.02 15.33c-1.183 0-2.157-1.085-2.157-2.419 0-1.333.956-2.419 2.157-2.419 1.21 0 2.176 1.096 2.157 2.42 0 1.333-.956 2.418-2.157 2.418zm7.975 0c-1.183 0-2.157-1.085-2.157-2.419 0-1.333.956-2.419 2.157-2.419 1.21 0 2.176 1.096 2.157 2.42 0 1.333-.946 2.418-2.157 2.418z" />
        </svg>
        Discord でログイン
      </Button>
      <p className="mt-4 text-center text-xs text-subtle-foreground">
        ログインすると Discord の表示名とアバターが使用されます。
      </p>
    </CenterCard>
  );
}

function loginErrorMessage(code: string): string {
  switch (code) {
    case "denied":
      return "Discord での認証がキャンセルされました。";
    case "invalid_state":
    case "missing_state_cookie":
      return "ログインの有効期限が切れました。もう一度お試しください。";
    case "exchange_failed":
      return "Discord との通信に失敗しました。もう一度お試しください。";
    case LOGOUT_ALL_INCOMPLETE:
      return "ログインの有効期限が切れていたため、すべての端末からのログアウトは完了していません。ログインし直してから、設定画面でもう一度実行してください。";
    case "unavailable":
      return "サーバーが一時的に利用できません。時間をおいてお試しください。";
    default:
      return "ログインに失敗しました。もう一度お試しください。";
  }
}
