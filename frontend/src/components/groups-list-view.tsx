import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  ArrowLeft,
  Check,
  Copy,
  Crown,
  Loader2,
  Plus,
  User,
  Users,
} from "lucide-react";
import { type ReactNode, useState } from "react";
import { Link, useNavigate } from "react-router";
import { toast } from "sonner";
import { EmptyState, PageHeader } from "@/components/page";
import { Button } from "@/components/ui/button";
import { Card } from "@/components/ui/card";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { NativeSelect } from "@/components/ui/native-select";
import { Skeleton } from "@/components/ui/skeleton";
import { Switch } from "@/components/ui/switch";
import { AvatarStack, UserAvatar } from "@/components/user-avatar";
import { useCopy } from "@/hooks/use-copy";
import {
  createGroup,
  createInvite,
  formatGroupDisplayName,
  type GroupListItem,
  getGroups,
  updateMyMembership,
} from "@/lib/groups-api";
import { cn } from "@/lib/utils";

type ModalStep =
  null | "choose" | "group" | "personal-pending" | "personal-result";

export function GroupsListView() {
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [modalStep, setModalStep] = useState<ModalStep>(null);
  const [newName, setNewName] = useState("");
  const [newPolicy, setNewPolicy] = useState("group");
  const [inviteUrl, setInviteUrl] = useState("");
  const [createdGroupId, setCreatedGroupId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const { state: copyState, copy, reset: resetCopy } = useCopy();

  const { data: groups, isLoading } = useQuery({
    queryKey: ["groups"],
    queryFn: getGroups,
  });

  const closeModal = () => {
    const groupId = createdGroupId;
    setModalStep(null);
    setNewName("");
    setNewPolicy("group");
    setInviteUrl("");
    resetCopy();
    setError(null);
    setCreatedGroupId(null);
    if (groupId) {
      queryClient.invalidateQueries({ queryKey: ["groups"] });
      navigate(`/groups/${groupId}`);
    }
  };

  const handlePersonal = async () => {
    setModalStep("personal-pending");
    setError(null);
    try {
      const group = await createGroup({});
      try {
        const invite = await createInvite(group.id, {
          max_uses: 1,
          expires_in_hours: 24,
        });
        setInviteUrl(`${window.location.origin}/invite/${invite.token}`);
        setCreatedGroupId(group.id);
        setModalStep("personal-result");
        queryClient.invalidateQueries({ queryKey: ["groups"] });
      } catch {
        queryClient.invalidateQueries({ queryKey: ["groups"] });
        setError("招待リンクの作成に失敗しました。共有一覧をご確認ください。");
        setModalStep("choose");
      }
    } catch {
      setError("作成に失敗しました。もう一度お試しください。");
      setModalStep("choose");
    }
  };

  const createGroupMutation = useMutation({
    mutationFn: () =>
      createGroup({
        name: newName.trim() || undefined,
        invite_policy: newPolicy,
      }),
    onSuccess: (group) => {
      queryClient.invalidateQueries({ queryKey: ["groups"] });
      setModalStep(null);
      setNewName("");
      setNewPolicy("group");
      toast.success("グループを作成しました");
      navigate(`/groups/${group.id}`);
    },
  });

  const sharingMutation = useMutation({
    mutationFn: ({ groupId, sharing }: { groupId: string; sharing: boolean }) =>
      updateMyMembership(groupId, sharing),
    onSuccess: (_d, { sharing }) => {
      queryClient.invalidateQueries({ queryKey: ["groups"] });
      toast.success(
        sharing
          ? "心拍データの共有を開始しました"
          : "心拍データの共有を停止しました",
      );
    },
    onError: () => toast.error("共有設定を変更できませんでした"),
  });

  const sections = groups
    ? [
        { label: "個人", items: groups.filter((g) => g.member_count === 2) },
        { label: "グループ", items: groups.filter((g) => g.member_count >= 3) },
        {
          label: "空のグループ",
          items: groups.filter((g) => g.member_count === 1),
        },
      ].filter((s) => s.items.length > 0)
    : [];

  return (
    <div>
      <PageHeader
        title="共有グループ"
        description="心拍データを共有している相手とグループ"
        actions={
          <Button onClick={() => setModalStep("choose")}>
            <Plus aria-hidden="true" />
            新しい共有
          </Button>
        }
      />

      <Dialog
        open={modalStep !== null}
        onOpenChange={(open) => !open && closeModal()}
      >
        <DialogContent>
          {modalStep === "choose" && (
            <>
              <DialogHeader>
                <DialogTitle>誰と共有しますか？</DialogTitle>
                <DialogDescription>後からでも変更できます。</DialogDescription>
              </DialogHeader>
              {error && <p className="text-sm text-red-400">{error}</p>}
              <div className="grid grid-cols-2 gap-3">
                <ChoiceButton
                  icon={<User />}
                  title="個人"
                  description="特定の 1 人と共有"
                  onClick={handlePersonal}
                />
                <ChoiceButton
                  icon={<Users />}
                  title="グループ"
                  description="複数人で共有"
                  onClick={() => setModalStep("group")}
                />
              </div>
            </>
          )}

          {modalStep === "personal-pending" && (
            <div
              className="flex flex-col items-center gap-3 py-10"
              role="status"
            >
              <DialogTitle className="sr-only">作成中</DialogTitle>
              <Loader2
                className="size-7 animate-spin text-muted-foreground"
                aria-hidden="true"
              />
              <p className="text-sm text-muted-foreground">作成中...</p>
            </div>
          )}

          {modalStep === "personal-result" && (
            <>
              <DialogHeader>
                <DialogTitle>招待リンクを共有してください</DialogTitle>
                <DialogDescription>
                  このリンクは 1 回のみ使用でき、24 時間後に期限切れになります。
                </DialogDescription>
              </DialogHeader>
              <div className="flex items-center gap-2 rounded-lg border bg-white/[0.03] p-1.5 pl-3">
                <input
                  type="text"
                  readOnly
                  value={inviteUrl}
                  aria-label="招待リンク"
                  onFocus={(e) => e.currentTarget.select()}
                  className="min-w-0 flex-1 bg-transparent font-mono text-xs text-secondary-foreground outline-none"
                />
                <Button
                  size="sm"
                  onClick={() => copy(inviteUrl, "招待リンクをコピーしました")}
                >
                  {copyState === "copied" ? (
                    <Check aria-hidden="true" />
                  ) : (
                    <Copy aria-hidden="true" />
                  )}
                  {copyState === "copied" ? "コピー済み" : "コピー"}
                </Button>
              </div>
              <DialogFooter>
                <Button variant="secondary" onClick={closeModal}>
                  グループを開く
                </Button>
              </DialogFooter>
            </>
          )}

          {modalStep === "group" && (
            <form
              className="grid gap-4"
              onSubmit={(e) => {
                e.preventDefault();
                createGroupMutation.mutate();
              }}
            >
              <DialogHeader>
                <DialogTitle>グループを作成</DialogTitle>
                <DialogDescription>
                  作成後に招待リンクを発行してメンバーを招待できます。
                </DialogDescription>
              </DialogHeader>
              <div className="grid gap-2">
                <Label htmlFor="new-group-name">グループ名（任意）</Label>
                <Input
                  id="new-group-name"
                  value={newName}
                  onChange={(e) => setNewName(e.target.value)}
                  maxLength={50}
                  placeholder="未設定の場合、メンバー名が表示されます"
                />
              </div>
              <div className="grid gap-2">
                <Label htmlFor="new-group-policy">招待できる人</Label>
                <NativeSelect
                  id="new-group-policy"
                  value={newPolicy}
                  onChange={(e) => setNewPolicy(e.target.value)}
                >
                  <option value="group">オーナーのみ</option>
                  <option value="group+">メンバー全員</option>
                </NativeSelect>
              </div>
              {createGroupMutation.isError && (
                <p className="text-sm text-red-400">
                  作成に失敗しました。もう一度お試しください。
                </p>
              )}
              <DialogFooter>
                <Button variant="ghost" onClick={() => setModalStep("choose")}>
                  <ArrowLeft aria-hidden="true" />
                  戻る
                </Button>
                <Button
                  type="submit"
                  disabled={
                    createGroupMutation.isPending ||
                    [...newName.trim()].length > 50
                  }
                >
                  {createGroupMutation.isPending && (
                    <Loader2 className="animate-spin" aria-hidden="true" />
                  )}
                  作成
                </Button>
              </DialogFooter>
            </form>
          )}
        </DialogContent>
      </Dialog>

      {isLoading && (
        <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {Array.from({ length: 3 }, (_, i) => (
            // biome-ignore lint/suspicious/noArrayIndexKey: 固定数のスケルトンで並び替えは起きない
            <Card key={i} className="p-5">
              <div className="flex items-center gap-3">
                <Skeleton className="size-9 rounded-full" />
                <Skeleton className="h-4 w-32" />
              </div>
              <Skeleton className="mt-6 h-5 w-full" />
            </Card>
          ))}
        </div>
      )}

      {groups && groups.length === 0 && (
        <Card>
          <EmptyState
            icon={<Users />}
            title="まだ共有がありません"
            description="「新しい共有」から招待リンクを作るか、受け取った招待リンクから参加してください。"
            action={
              <Button variant="outline" onClick={() => setModalStep("choose")}>
                <Plus aria-hidden="true" />
                新しい共有
              </Button>
            }
            className="py-16"
          />
        </Card>
      )}

      {sections.map((s) => (
        <section key={s.label} className="mb-8">
          <h2 className="mb-3 flex items-center gap-2 text-sm font-medium text-muted-foreground">
            {s.label}
            <span className="rounded-full bg-white/[0.06] px-1.5 text-xs tabular-nums">
              {s.items.length}
            </span>
          </h2>
          <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
            {s.items.map((group) => (
              <GroupCard
                key={group.id}
                group={group}
                onToggleSharing={(sharing) =>
                  sharingMutation.mutate({ groupId: group.id, sharing })
                }
                toggling={
                  sharingMutation.isPending &&
                  sharingMutation.variables?.groupId === group.id
                }
              />
            ))}
          </div>
        </section>
      ))}
    </div>
  );
}

function ChoiceButton({
  icon,
  title,
  description,
  onClick,
}: {
  icon: ReactNode;
  title: string;
  description: string;
  onClick: () => void;
}) {
  return (
    <button
      type="button"
      onClick={onClick}
      className="group flex flex-col items-center gap-2 rounded-xl border bg-white/[0.02] p-5 text-center transition-colors outline-none hover:border-rose-400/40 hover:bg-rose-400/[0.04] focus-visible:ring-2 focus-visible:ring-ring"
    >
      <span className="flex size-11 items-center justify-center rounded-full bg-white/[0.05] text-muted-foreground transition-colors group-hover:text-rose-300 [&_svg]:size-5">
        {icon}
      </span>
      <span className="font-medium">{title}</span>
      <span className="text-xs text-muted-foreground">{description}</span>
    </button>
  );
}

function GroupCard({
  group,
  onToggleSharing,
  toggling,
}: {
  group: GroupListItem;
  onToggleSharing: (sharing: boolean) => void;
  toggling: boolean;
}) {
  const title = formatGroupDisplayName(
    group.display_name,
    group.name,
    group.member_count,
  );
  const switchId = `share-${group.id}`;
  const soloOther =
    group.member_count >= 2 ? group.member_previews[0] : undefined;
  return (
    // The whole card is clickable through the title link's ::after overlay;
    // the switch sits above it so it is not a control nested in a link.
    <Card className="group relative flex flex-col gap-4 p-4 transition-colors hover:border-white/15 hover:bg-white/[0.02] has-[a:focus-visible]:ring-2 has-[a:focus-visible]:ring-ring">
      <div className="flex items-center gap-3">
        {group.member_count <= 2 ? (
          // 1:1 share: just the other person (previews list others first, the
          // viewer last). A solo group has no one else to show.
          <UserAvatar
            src={soloOther?.avatar_url}
            name={soloOther?.display_name ?? "?"}
            size="xl"
          />
        ) : (
          <AvatarStack
            people={group.member_previews}
            total={group.member_count}
            max={3}
          />
        )}
        <div className="min-w-0 flex-1">
          <Link
            to={`/groups/${group.id}`}
            className="block truncate font-medium outline-none after:absolute after:inset-0 after:rounded-xl"
          >
            {title}
          </Link>
          <p className="mt-0.5 flex items-center gap-1.5 text-xs text-muted-foreground">
            <span className="tabular-nums">{group.member_count}人</span>
            {group.my_role === "owner" && group.member_count !== 2 && (
              <>
                <span aria-hidden="true">·</span>
                <span className="inline-flex items-center gap-1 text-amber-300/90">
                  <Crown className="size-3" aria-hidden="true" />
                  オーナー
                </span>
              </>
            )}
            {group.member_count >= 3 && (
              <>
                <span aria-hidden="true">·</span>
                <span>
                  {group.invite_policy === "group+"
                    ? "全員招待可"
                    : "オーナーのみ招待可"}
                </span>
              </>
            )}
          </p>
        </div>
      </div>
      <div className="relative z-10 flex items-center justify-between rounded-lg border bg-white/[0.02] px-3 py-2">
        <label
          htmlFor={switchId}
          className="flex cursor-pointer items-center gap-2 text-sm"
        >
          <span
            aria-hidden="true"
            className={cn(
              "size-1.5 rounded-full",
              group.my_sharing ? "bg-emerald-400" : "bg-zinc-600",
            )}
          />
          <span
            className={
              group.my_sharing ? "text-foreground" : "text-muted-foreground"
            }
          >
            {group.my_sharing ? "自分の心拍を共有中" : "自分の心拍は非共有"}
          </span>
        </label>
        <Switch
          id={switchId}
          checked={group.my_sharing}
          disabled={toggling}
          onCheckedChange={onToggleSharing}
          aria-label={`${title} で心拍データを共有する`}
        />
      </div>
    </Card>
  );
}
