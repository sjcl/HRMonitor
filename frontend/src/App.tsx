import { Loader2, WifiOff } from "lucide-react";
import { useEffect } from "react";
import { Navigate, Outlet, Route, Routes } from "react-router";
import { AppShell } from "./components/app-shell";
import { Logo } from "./components/brand";
import { Button } from "./components/ui/button";
import { useAppUpdate } from "./hooks/use-app-update";
import { useCurrentUser } from "./lib/auth";
import { redirectToLogin } from "./lib/http";
import { GroupDetailPage } from "./pages/group-detail";
import { GroupsPage } from "./pages/groups";
import { InvitePage } from "./pages/invite";
import { LoginPage } from "./pages/login";
import { MePage } from "./pages/me";
import { NotFoundPage } from "./pages/not-found";
import { SettingsPage } from "./pages/settings";
import { UserDetailPage } from "./pages/user-detail";

/**
 * Gate for the authenticated area.
 *
 * UI control only. Every route it wraps is also enforced by the API, which
 * checks the access token on each request and re-reads group membership and
 * visibility from the database — nothing here is a security boundary, and it
 * must not be mistaken for one.
 */
export function ProtectedRoute() {
  const {
    data: user,
    isPending,
    isError,
    isFetching,
    refetch,
  } = useCurrentUser();

  useEffect(() => {
    if (!isPending && !isError && user === null) redirectToLogin();
  }, [isPending, isError, user]);

  if (isPending) {
    return (
      <div
        className="flex min-h-dvh flex-col items-center justify-center gap-4"
        role="status"
      >
        <Logo compact className="animate-pulse" />
        <span className="sr-only">読み込み中...</span>
      </div>
    );
  }

  if (isError) {
    // Distinct from "logged out": the session store is unreachable, and the
    // query keeps polling in the background. Sending the user to /login here
    // would turn a brief outage into a forced re-login. The wording follows
    // what is actually happening — claiming "retrying..." between polls is how
    // this screen used to look stuck.
    return (
      <div
        className="flex min-h-dvh flex-col items-center justify-center gap-4 px-6 text-center"
        role="alert"
      >
        <div className="flex size-11 items-center justify-center rounded-full border border-amber-400/20 bg-amber-400/10 text-amber-300">
          <WifiOff className="size-5" aria-hidden="true" />
        </div>
        <p className="text-sm text-muted-foreground">
          {isFetching
            ? "サーバーに接続できません。再試行しています..."
            : "サーバーに接続できません。"}
        </p>
        <Button
          variant="outline"
          onClick={() => void refetch()}
          disabled={isFetching}
        >
          {isFetching && (
            <Loader2 className="animate-spin" aria-hidden="true" />
          )}
          再試行
        </Button>
      </div>
    );
  }

  if (user === null) return null;

  return (
    <AppShell user={user}>
      <Outlet />
    </AppShell>
  );
}

/** Shell for routes rendered without the authenticated chrome. */
function PublicLayout() {
  return (
    <main>
      <Outlet />
    </main>
  );
}

export function App() {
  useAppUpdate();
  return (
    <Routes>
      <Route element={<PublicLayout />}>
        <Route path="/login" element={<LoginPage />} />
        <Route path="/invite/:token" element={<InvitePage />} />
      </Route>

      <Route element={<ProtectedRoute />}>
        <Route index element={<Navigate to="/me" replace />} />
        <Route path="/me" element={<MePage />} />
        {/* Kept as a redirect: the old list page linked here. */}
        <Route path="/users" element={<Navigate to="/me" replace />} />
        <Route path="/users/:id" element={<UserDetailPage />} />
        <Route path="/groups" element={<GroupsPage />} />
        <Route path="/groups/:id" element={<GroupDetailPage />} />
        <Route path="/settings" element={<SettingsPage />} />
      </Route>

      <Route path="*" element={<NotFoundPage />} />
    </Routes>
  );
}
