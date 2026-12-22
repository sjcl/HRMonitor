import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  AlertTriangle,
  ArrowLeft,
  Check,
  Copy,
  Crown,
  Link2,
  Loader2,
  LogOut,
  Settings2,
  Trash2,
  Users,
} from "lucide-react";
import { useEffect, useMemo, useState } from "react";
import { Link, useNavigate, useParams } from "react-router";
import { toast } from "sonner";
import { useConfirm } from "../components/confirm-dialog";
import {
  GroupHeartRateChart,
  useMemberColors,
} from "../components/group-heart-rate-chart";
import { EmptyState, PageHeader, SectionLabel } from "../components/page";
import { Badge } from "../components/ui/badge";
import { Button } from "../components/ui/button";
import { Card } from "../components/ui/card";
import { Input } from "../components/ui/input";
import { Label } from "../components/ui/label";
import { NativeSelect } from "../components/ui/native-select";
import {
  Sheet,
  SheetBody,
  SheetContent,
  SheetDescription,
  SheetHeader,
  SheetTitle,
} from "../components/ui/sheet";
import { Skeleton } from "../components/ui/skeleton";
import { Switch } from "../components/ui/switch";
import { UserAvatar } from "../components/user-avatar";
import { WsStatusBadge } from "../components/ws-status-badge";
import { useCopy } from "../hooks/use-copy";
import { useNow } from "../hooks/use-now";
import { useRefreshOnReturn } from "../hooks/use-refresh-on-return";
import { ApiError, getSelfUser } from "../lib/api";
import { CURRENT_USER_KEY, useCurrentUser } from "../lib/auth";
import { formatClock } from "../lib/dates";
import { formatStaleAge, isStale } from "../lib/freshness";
import {
  createInvite,
  deleteGroup,
  formatGroupDisplayName,
  type GroupDetail,
  type GroupMemberInfo,
  getGroup,
  leaveGroup,
  listInvites,
  revokeInvite,
  updateGroup,
  updateMyMembership,
} from "../lib/groups-api";
import { cn } from "../lib/utils";
import { type LatestHeartRate, useGroupHeartRateWs } from "../lib/ws";
import { buildZones, ZonesProvider, zoneFor } from "../lib/zones";

export function GroupDetailPage() {
  const { id = "" } = useParams<{ id: string }>();
  const { data: currentUser } = useCurrentUser();
  const queryClient = useQueryClient();

  const {
    data: group,
    isLoading,
    error,
  } = useQuery({
    queryKey: ["group", id],
    queryFn: () => getGroup(id),
  });
  // Member tiles use each member's zones, the chart bands the viewer's own.
  useRefreshOnReturn(["group", id], () => getGroup(id));
  useRefreshOnReturn(CURRENT_USER_KEY, getSelfUser);

  const {
    data: liveHrData,
    reconnectCount,
    status: wsStatus,
  } = useGroupHeartRateWs(group && !error ? id : null, {
    // The gateway closed with 4403 (left, removed, or the group was deleted):
    // refetch so the 404 lands and the page switches to its error view.
    onRevoked: () => queryClient.invalidateQueries({ queryKey: ["group", id] }),
  });

  const [settingsOpen, setSettingsOpen] = useState(false);
  const [pinned, setPinned] = useState<string | null>(null);
  const [hovered, setHovered] = useState<string | null>(null);

  const sharingMutation = useMutation({
    mutationFn: (sharing: boolean) => updateMyMembership(id, sharing),
    onSuccess: (_d, sharing) => {
      queryClient.invalidateQueries({ queryKey: ["group", id] });
      queryClient.invalidateQueries({ queryKey: ["groups"] });
      toast.success(
        sharing
          ? "心拍データの共有を開始しました"
          : "心拍データの共有を停止しました",
      );
    },
    onError: () => toast.error("共有設定を変更できませんでした"),
  });

  const title = group
    ? formatGroupDisplayName(
        group.display_name,
        group.name,
        group.members.length,
      )
    : "";

  useEffect(() => {
    if (title) document.title = `${title} | HR Monitor`;
  }, [title]);

  const memberColors = useMemberColors(
    group?.members ?? [],
    currentUser?.id ?? "",
  );

  const backLink = (
    <Link
      to="/groups"
      className="mb-4 inline-flex items-center gap-1.5 rounded-md text-sm text-muted-foreground transition-colors outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
    >
      <ArrowLeft className="size-4" aria-hidden="true" />
      共有グループ
    </Link>
  );

  if (isLoading) {
    return (
      <div role="status" aria-label="読み込み中">
        {backLink}
        <Skeleton className="mb-6 h-8 w-56" />
        <Card className="p-5">
          <Skeleton className="h-[340px] w-full" />
        </Card>
      </div>
    );
  }
  // Checked before `group`: a failed refetch keeps the previous data, and a
  // revoked viewer must not keep seeing it.
  if (error || !group) {
    const gone = error
      ? error instanceof ApiError &&
        (error.status === 404 || error.status === 403)
      : true;
    return (
      <div>
        {backLink}
        <Card>
          <EmptyState
            icon={gone ? <Users /> : <AlertTriangle />}
            tone={gone ? "default" : "error"}
            title={
              gone
                ? "グループが見つかりません"
                : "グループを読み込めませんでした"
            }
            description={
              gone
                ? "退出したか、グループが削除された可能性があります。"
                : undefined
            }
            action={
              <Button variant="outline" asChild>
                <Link to="/groups">共有グループ一覧へ</Link>
              </Button>
            }
            className="py-16"
          />
        </Card>
      </div>
    );
  }

  const isPair = group.members.length === 2;

  return (
    <div>
      {backLink}
      <PageHeader
        title={title}
        description={
          <span className="flex flex-wrap items-center gap-x-2 gap-y-1">
            <span className="tabular-nums">
              {group.members.length}人のメンバー
            </span>
            {group.name && !isPair && (
              <>
                <span aria-hidden="true">·</span>
                <span>グループ名: {group.name}</span>
              </>
            )}
          </span>
        }
        actions={
          <>
            <WsStatusBadge status={wsStatus} />
            <label className="flex h-9 cursor-pointer items-center gap-2 rounded-md border px-3 text-sm">
              <span
                className={
                  group.my_sharing ? "text-foreground" : "text-muted-foreground"
                }
              >
                {group.my_sharing ? "共有中" : "非共有"}
              </span>
              <Switch
                checked={group.my_sharing}
                disabled={sharingMutation.isPending}
                onCheckedChange={(v) => sharingMutation.mutate(v)}
                aria-label="このグループで心拍データを共有する"
              />
            </label>
            <Button variant="outline" onClick={() => setSettingsOpen(true)}>
              <Settings2 aria-hidden="true" />
              グループ設定
            </Button>
          </>
        }
      />

      <div className="space-y-6">
        {currentUser?.id && (
          // Several people on one chart: the bands follow the viewer's own
          // zones. Each member tile below uses that member's.
          <ZonesProvider settings={currentUser.heart_rate_zones}>
            <GroupHeartRateChart
              groupId={id}
              members={group.members}
              currentUserId={currentUser.id}
              liveHrData={liveHrData}
              wsReconnectCount={reconnectCount}
              highlighted={hovered ?? pinned}
              onHighlight={setPinned}
            />
          </ZonesProvider>
        )}

        <section>
          <h2 className="mb-3 flex items-center gap-2 text-sm font-medium text-muted-foreground">
            メンバー
            <span className="rounded-full bg-white/[0.06] px-1.5 text-xs tabular-nums">
              {group.members.length}
            </span>
          </h2>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
            {group.members.map((member) => (
              <MemberTile
                key={member.user_id}
                groupId={id}
                member={member}
                hr={liveHrData.get(member.user_id)}
                color={memberColors.get(member.user_id)}
                isSelf={member.user_id === currentUser?.id}
                showOwner={!isPair}
                highlighted={(hovered ?? pinned) === member.user_id}
                onHover={setHovered}
              />
            ))}
          </div>
        </section>
      </div>

      <GroupSettingsSheet
        open={settingsOpen}
        onOpenChange={setSettingsOpen}
        group={group}
        currentUserId={currentUser?.id}
        onToggleSharing={(v) => sharingMutation.mutate(v)}
        sharingPending={sharingMutation.isPending}
      />
    </div>
  );
}

/**
 * One member's live tile. Owns its `useNow` tick so the 10 s refresh
 * re-renders only these cells, not the whole page and its chart. Past 30 s
 * (`STALE_AFTER_SECS`) the value is toned down and labelled with its age so
 * it is not read as live.
 */
function MemberTile({
  groupId,
  member,
  hr,
  color,
  isSelf,
  showOwner,
  highlighted,
  onHover,
}: {
  groupId: string;
  member: GroupMemberInfo;
  hr: LatestHeartRate | undefined;
  color: string | undefined;
  isSelf: boolean;
  showOwner: boolean;
  highlighted: boolean;
  onHover: (userId: string | null) => void;
}) {
  const now = useNow();
  const stale = hr ? isStale(hr.recorded_at, now) : true;
  const zones = useMemo(
    () => buildZones(member.heart_rate_zones),
    [member.heart_rate_zones],
  );
  const zone = hr ? zoneFor(hr.bpm, zones) : null;
  const live = !!hr && !stale;
  const charted = member.sharing || isSelf;

  return (
    <Card
      onMouseEnter={() => charted && onHover(member.user_id)}
      onMouseLeave={() => onHover(null)}
      className={cn(
        "group relative overflow-hidden p-4 transition-colors hover:border-white/15 has-[a:focus-visible]:ring-2 has-[a:focus-visible]:ring-ring",
        highlighted && "border-white/20 bg-white/[0.03]",
      )}
    >
      {color && charted && (
        <span
          aria-hidden="true"
          className="absolute inset-y-0 left-0 w-0.5"
          style={{ backgroundColor: color, opacity: highlighted ? 1 : 0.5 }}
        />
      )}
      <div className="flex items-center gap-3">
        <UserAvatar
          src={member.avatar_url}
          name={member.display_name}
          size="lg"
        />
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-1.5">
            <Link
              to={`/users/${member.user_id}?from=${groupId}`}
              className="truncate font-medium outline-none after:absolute after:inset-0"
            >
              {member.display_name}
            </Link>
            {isSelf && (
              <span className="shrink-0 text-xs text-subtle-foreground">
                (自分)
              </span>
            )}
            {showOwner && member.role === "owner" && (
              <Crown
                className="size-3.5 shrink-0 text-amber-300/90"
                aria-label="オーナー"
              />
            )}
          </div>
          <div className="mt-0.5">
            {member.sharing ? (
              <Badge variant="success" className="px-1.5 py-0 text-[10px]">
                共有中
              </Badge>
            ) : (
              <Badge variant="outline" className="px-1.5 py-0 text-[10px]">
                非共有
              </Badge>
            )}
          </div>
        </div>
        <div className="text-right">
          <div className="flex items-baseline justify-end gap-1">
            <span
              className={cn(
                "text-3xl leading-none font-semibold tracking-tight tabular-nums",
                live && zone ? zone.text : "text-zinc-500",
              )}
            >
              {hr ? hr.bpm : "—"}
            </span>
            <span className="text-xs text-subtle-foreground">BPM</span>
          </div>
          <div className="mt-1 text-[11px] text-muted-foreground tabular-nums">
            {hr ? (
              stale ? (
                formatStaleAge(hr.recorded_at, now)
              ) : (
                <span className="inline-flex items-center gap-1">
                  {zone && (
                    <span
                      className="size-1.5 rounded-full"
                      style={{ backgroundColor: zone.color }}
                      aria-hidden="true"
                    />
                  )}
                  {zone?.label} · {formatClock(hr.recorded_at)}
                </span>
              )
            ) : (
              <span>&nbsp;</span>
            )}
          </div>
        </div>
      </div>
    </Card>
  );
}

type SettingsProps = {
  group: GroupDetail;
  currentUserId: string | undefined;
  onToggleSharing: (sharing: boolean) => void;
  sharingPending: boolean;
};

function GroupSettingsSheet({
  open,
  onOpenChange,
  ...props
}: SettingsProps & { open: boolean; onOpenChange: (open: boolean) => void }) {
  return (
    <Sheet open={open} onOpenChange={onOpenChange}>
      <SheetContent>
        <GroupSettingsBody {...props} />
      </SheetContent>
    </Sheet>
  );
}

function GroupSettingsBody({
  group,
  currentUserId,
  onToggleSharing,
  sharingPending,
}: SettingsProps) {
  const id = group.id;
  const navigate = useNavigate();
  const queryClient = useQueryClient();
  const confirm = useConfirm();
  const isOwner = group.my_role === "owner";
  const canInvite = isOwner || group.invite_policy === "group+";

  // Lives inside SheetContent, which unmounts on close: every opening starts
  // from the saved values and forgets the previous one-time invite link.
  const [newInviteToken, setNewInviteToken] = useState<string | null>(null);
  const { state: copyState, copy, reset: resetCopy } = useCopy();

  const { data: invites, isLoading: invitesLoading } = useQuery({
    queryKey: ["group-invites", id],
    queryFn: () => listInvites(id),
    enabled: canInvite,
  });

  const deleteMutation = useMutation({
    mutationFn: () => deleteGroup(id),
    onSuccess: () => {
      toast.success("グループを削除しました");
      navigate("/groups");
    },
    onError: () => toast.error("グループを削除できませんでした"),
  });

  const leaveMutation = useMutation({
    mutationFn: () => leaveGroup(id),
    onSuccess: () => {
      toast.success("グループから退出しました");
      navigate("/groups");
    },
    onError: () => toast.error("グループから退出できませんでした"),
  });

  const createInviteMutation = useMutation({
    mutationFn: () => createInvite(id, {}),
    onSuccess: (data) => {
      setNewInviteToken(data.token);
      resetCopy();
      queryClient.invalidateQueries({ queryKey: ["group-invites", id] });
    },
    onError: () => toast.error("招待リンクを作成できませんでした"),
  });

  const revokeMutation = useMutation({
    mutationFn: (inviteId: string) => revokeInvite(id, inviteId),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["group-invites", id] });
      toast.success("招待リンクを無効化しました");
    },
    onError: () => toast.error("招待リンクを無効化できませんでした"),
  });

  const inviteUrl = newInviteToken
    ? `${window.location.origin}/invite/${newInviteToken}`
    : null;

  return (
    <>
      <SheetHeader>
        <SheetTitle>グループ設定</SheetTitle>
        <SheetDescription className="truncate">
          {formatGroupDisplayName(
            group.display_name,
            group.name,
            group.members.length,
          )}
        </SheetDescription>
      </SheetHeader>
      <SheetBody>
        <section>
          <SectionLabel>共有</SectionLabel>
          <label className="flex cursor-pointer items-start justify-between gap-4 rounded-lg border bg-white/[0.02] p-4">
            <span>
              <span className="block text-sm font-medium">
                心拍データの共有
              </span>
              <span className="mt-1 block text-xs text-muted-foreground">
                このグループのメンバーに自分の心拍データを公開します。
              </span>
            </span>
            <Switch
              checked={group.my_sharing}
              disabled={sharingPending}
              onCheckedChange={onToggleSharing}
              aria-label="心拍データの共有"
            />
          </label>
        </section>

        {canInvite && (
          <section>
            <div className="mb-3 flex items-center justify-between">
              <SectionLabel className="mb-0">招待</SectionLabel>
              <Button
                size="sm"
                onClick={() => createInviteMutation.mutate()}
                disabled={createInviteMutation.isPending}
              >
                {createInviteMutation.isPending ? (
                  <Loader2 className="animate-spin" aria-hidden="true" />
                ) : (
                  <Link2 aria-hidden="true" />
                )}
                招待リンクを作成
              </Button>
            </div>

            {inviteUrl && (
              <div className="mb-3 rounded-lg border border-emerald-400/20 bg-emerald-400/[0.06] p-3">
                <p className="mb-2 text-xs text-emerald-300">
                  招待リンクを作成しました。このリンクは一度だけ表示されます。
                </p>
                <div className="flex items-center gap-2">
                  <Input
                    readOnly
                    value={inviteUrl}
                    aria-label="招待リンク"
                    onFocus={(e) => e.currentTarget.select()}
                    className="font-mono text-xs"
                  />
                  <Button
                    size="sm"
                    variant="secondary"
                    onClick={() =>
                      copy(inviteUrl, "招待リンクをコピーしました")
                    }
                  >
                    {copyState === "copied" ? (
                      <Check aria-hidden="true" />
                    ) : (
                      <Copy aria-hidden="true" />
                    )}
                    {copyState === "copied" ? "コピー済み" : "コピー"}
                  </Button>
                </div>
              </div>
            )}

            {invitesLoading ? (
              <Skeleton className="h-14 w-full" />
            ) : invites && invites.length > 0 ? (
              <ul className="divide-y rounded-lg border">
                {invites.map((invite) => (
                  <li
                    key={invite.id}
                    className="flex items-center justify-between gap-3 px-3 py-2.5"
                  >
                    <div className="min-w-0 text-xs text-muted-foreground">
                      <p className="truncate text-sm text-secondary-foreground">
                        {invite.created_by_name}が作成
                      </p>
                      <p className="mt-0.5 tabular-nums">
                        {new Date(invite.expires_at * 1000).toLocaleDateString(
                          "ja-JP",
                        )}
                        まで
                        {invite.max_uses && (
                          <>
                            {" "}
                            · {invite.use_count}/{invite.max_uses}回使用
                          </>
                        )}
                      </p>
                    </div>
                    {(isOwner || invite.created_by === currentUserId) && (
                      <Button
                        size="sm"
                        variant="destructive-outline"
                        disabled={revokeMutation.isPending}
                        onClick={async () => {
                          const ok = await confirm({
                            title: "招待リンクを無効化しますか？",
                            description:
                              "このリンクからは参加できなくなります。",
                            confirmLabel: "無効化",
                            destructive: true,
                          });
                          if (ok) revokeMutation.mutate(invite.id);
                        }}
                      >
                        無効化
                      </Button>
                    )}
                  </li>
                ))}
              </ul>
            ) : (
              <p className="rounded-lg border border-dashed px-3 py-4 text-center text-sm text-muted-foreground">
                有効な招待はありません。
              </p>
            )}
          </section>
        )}

        {isOwner && (
          <section>
            <SectionLabel>グループ情報</SectionLabel>
            <GroupInfoForm group={group} />
          </section>
        )}

        <section>
          <SectionLabel>危険な操作</SectionLabel>
          <div className="flex items-center justify-between gap-4 rounded-lg border border-red-400/20 bg-red-400/[0.04] p-4">
            <div>
              <p className="text-sm font-medium text-red-300">
                {isOwner ? "グループを削除" : "グループから退出"}
              </p>
              <p className="mt-1 text-xs text-muted-foreground">
                {isOwner
                  ? "グループを削除し、メンバー全員が退出します。"
                  : "このグループから退出します。"}
              </p>
            </div>
            {isOwner ? (
              <Button
                variant="destructive"
                size="sm"
                disabled={deleteMutation.isPending}
                onClick={async () => {
                  const ok = await confirm({
                    title: "このグループを削除しますか？",
                    description: "メンバー全員が退出され、元に戻せません。",
                    confirmLabel: "削除する",
                    destructive: true,
                  });
                  if (ok) deleteMutation.mutate();
                }}
              >
                <Trash2 aria-hidden="true" />
                削除
              </Button>
            ) : (
              <Button
                variant="destructive"
                size="sm"
                disabled={leaveMutation.isPending}
                onClick={async () => {
                  const ok = await confirm({
                    title: "このグループから退出しますか？",
                    description: "再び参加するには新しい招待リンクが必要です。",
                    confirmLabel: "退出する",
                    destructive: true,
                  });
                  if (ok) leaveMutation.mutate();
                }}
              >
                <LogOut aria-hidden="true" />
                退出
              </Button>
            )}
          </div>
        </section>
      </SheetBody>
    </>
  );
}

function GroupInfoForm({ group }: { group: GroupDetail }) {
  const queryClient = useQueryClient();
  const [editName, setEditName] = useState(group.name ?? "");
  const [editPolicy, setEditPolicy] = useState(group.invite_policy);

  const updateMutation = useMutation({
    mutationFn: () =>
      updateGroup(group.id, {
        name: editName.trim(),
        invite_policy: editPolicy,
      }),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["group", group.id] });
      queryClient.invalidateQueries({ queryKey: ["groups"] });
      toast.success("グループ情報を保存しました");
    },
    onError: () => toast.error("保存できませんでした"),
  });

  const formDirty =
    editName !== (group.name ?? "") || editPolicy !== group.invite_policy;

  return (
    <form
      className="grid gap-4"
      onSubmit={(e) => {
        e.preventDefault();
        updateMutation.mutate();
      }}
    >
      <div className="grid gap-2">
        <Label htmlFor="edit-group-name">グループ名</Label>
        <Input
          id="edit-group-name"
          value={editName}
          onChange={(e) => setEditName(e.target.value)}
          maxLength={50}
          placeholder="未設定の場合、メンバー名が表示されます"
        />
      </div>
      <div className="grid gap-2">
        <Label htmlFor="edit-group-policy">招待できる人</Label>
        <NativeSelect
          id="edit-group-policy"
          value={editPolicy}
          onChange={(e) => setEditPolicy(e.target.value)}
        >
          <option value="group">オーナーのみ</option>
          <option value="group+">メンバー全員</option>
        </NativeSelect>
      </div>
      <Button
        type="submit"
        className="justify-self-start"
        disabled={
          !formDirty ||
          updateMutation.isPending ||
          [...editName.trim()].length > 50
        }
      >
        {updateMutation.isPending && (
          <Loader2 className="animate-spin" aria-hidden="true" />
        )}
        保存
      </Button>
    </form>
  );
}
