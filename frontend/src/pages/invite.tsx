import { useMutation, useQuery } from "@tanstack/react-query";
import { CircleAlert, Clock, Loader2, Users } from "lucide-react";
import { type ReactNode, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import { CenterCard, EcgLine, Logo } from "../components/brand";
import { Button } from "../components/ui/button";
import { Switch } from "../components/ui/switch";
import type { ApiError } from "../lib/api";
import { useCurrentUser } from "../lib/auth";
import { acceptInvite, getInviteInfo } from "../lib/groups-api";

function InviteShell({ children }: { children: ReactNode }) {
  return (
    <CenterCard>
      <div className="mb-6 flex justify-center">
        <Logo />
      </div>
      {children}
    </CenterCard>
  );
}

function Loading({ label }: { label: string }) {
  return (
    <InviteShell>
      <div className="flex flex-col items-center gap-3 py-6" role="status">
        <Loader2
          className="size-6 animate-spin text-muted-foreground"
          aria-hidden="true"
        />
        <p className="text-sm text-muted-foreground">{label}</p>
      </div>
    </InviteShell>
  );
}

export function InvitePage() {
  const { token = "" } = useParams<{ token: string }>();
  const { data: currentUser, isPending: isLoading } = useCurrentUser();
  const navigate = useNavigate();

  const isLoggedIn = !!currentUser;

  const {
    data: invite,
    error,
    isLoading: inviteLoading,
  } = useQuery({
    queryKey: ["invite", token],
    queryFn: () => getInviteInfo(token),
    enabled: isLoggedIn,
    retry: false,
  });

  const [sharing, setSharing] = useState(true);

  const acceptMutation = useMutation({
    mutationFn: () => acceptInvite(token, sharing),
    onSuccess: (data) => {
      navigate(`/groups/${data.group_id}`);
    },
  });

  if (isLoading) return <Loading label="読み込み中..." />;

  // Not logged in: show login prompt
  if (!isLoggedIn) {
    return (
      <InviteShell>
        <div className="text-center">
          <IconBubble>
            <Users />
          </IconBubble>
          <h1 className="mt-4 text-xl font-semibold">グループへの招待</h1>
          <p className="mt-1.5 text-sm text-muted-foreground">
            グループに参加するにはログインが必要です。
          </p>
          <EcgLine className="mt-5" />
          <Button
            size="lg"
            asChild
            className="mt-5 w-full bg-[#5865F2] text-white hover:bg-[#4752C4]"
          >
            <a
              href={`/login?return_to=${encodeURIComponent(`/invite/${token}`)}`}
            >
              ログインして参加する
            </a>
          </Button>
        </div>
      </InviteShell>
    );
  }

  if (inviteLoading) return <Loading label="招待情報を読み込み中..." />;

  // API error
  if (error) {
    const apiError = error as ApiError;
    const message =
      apiError.status === 404
        ? "この招待リンクは存在しません。"
        : apiError.status === 410
          ? "この招待リンクは期限切れ、無効化済み、または使用回数の上限に達しています。"
          : apiError.status === 403
            ? "この招待リンクはあなた宛てではありません。"
            : "招待情報の取得に失敗しました。";
    return (
      <InviteShell>
        <div className="text-center">
          <IconBubble tone="error">
            <CircleAlert />
          </IconBubble>
          <h1 className="mt-4 text-xl font-semibold">招待エラー</h1>
          <p className="mt-1.5 text-sm text-muted-foreground">{message}</p>
          <Button variant="outline" asChild className="mt-6 w-full">
            <Link to="/me">マイ心拍へ</Link>
          </Button>
        </div>
      </InviteShell>
    );
  }

  if (!invite) return null;

  const displayName =
    invite.group_display_name ?? invite.group_name ?? "グループ";

  // Already a member
  if (invite.already_member) {
    return (
      <InviteShell>
        <div className="text-center">
          <IconBubble>
            <Users />
          </IconBubble>
          <h1 className="mt-4 text-xl font-semibold">{displayName}</h1>
          <p className="mt-1.5 text-sm text-muted-foreground">
            既にこのグループに参加しています。
          </p>
          <Button asChild className="mt-6 w-full">
            <Link to={`/groups/${invite.group_id}`}>グループを開く</Link>
          </Button>
        </div>
      </InviteShell>
    );
  }

  // Accept error
  const acceptError = acceptMutation.error as ApiError | null;
  const acceptErrorText = acceptError
    ? acceptError.status === 409
      ? "既にこのグループに参加しています。"
      : acceptError.status === 410
        ? "この招待リンクは無効です。"
        : acceptError.status === 403
          ? "この招待リンクはあなた宛てではありません。"
          : "参加に失敗しました。"
    : null;

  // Valid invite: show confirmation
  return (
    <InviteShell>
      <div className="text-center">
        <IconBubble>
          <Users />
        </IconBubble>
        <p className="mt-4 text-sm text-muted-foreground">
          {invite.inviter_name}さんからの招待
        </p>
        <h1 className="mt-1 text-xl font-semibold break-words">
          {displayName}
        </h1>
        <p className="mt-2 inline-flex items-center gap-1.5 text-xs text-subtle-foreground tabular-nums">
          <Clock className="size-3.5" aria-hidden="true" />
          有効期限: {new Date(invite.expires_at * 1000).toLocaleString("ja-JP")}
        </p>
      </div>

      <label className="mt-6 flex cursor-pointer items-center justify-between gap-4 rounded-lg border bg-white/[0.02] p-4">
        <span>
          <span className="block text-sm font-medium">
            心拍データを共有する
          </span>
          <span className="mt-0.5 block text-xs text-muted-foreground">
            参加後もグループ設定から変更できます。
          </span>
        </span>
        <Switch
          checked={sharing}
          onCheckedChange={setSharing}
          aria-label="心拍データを共有する"
        />
      </label>

      {acceptErrorText && (
        <p className="mt-4 text-center text-sm text-red-400">
          {acceptErrorText}
        </p>
      )}

      <Button
        size="lg"
        className="mt-6 w-full"
        onClick={() => acceptMutation.mutate()}
        disabled={acceptMutation.isPending}
      >
        {acceptMutation.isPending && (
          <Loader2 className="animate-spin" aria-hidden="true" />
        )}
        {acceptMutation.isPending ? "参加中..." : "グループに参加する"}
      </Button>
    </InviteShell>
  );
}

function IconBubble({
  children,
  tone = "default",
}: {
  children: ReactNode;
  tone?: "default" | "error";
}) {
  return (
    <div
      className={
        tone === "error"
          ? "mx-auto flex size-12 items-center justify-center rounded-full border border-red-400/20 bg-red-400/10 text-red-300 [&_svg]:size-5"
          : "mx-auto flex size-12 items-center justify-center rounded-full border border-rose-400/20 bg-rose-400/10 text-rose-300 [&_svg]:size-5"
      }
    >
      {children}
    </div>
  );
}
