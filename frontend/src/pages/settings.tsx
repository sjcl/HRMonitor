import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  Eye,
  EyeOff,
  KeyRound,
  Loader2,
  MonitorSmartphone,
  Radio,
  UserRound,
} from "lucide-react";
import { type ReactNode, useEffect, useState } from "react";
import { useLocation, useSearchParams } from "react-router";
import { toast } from "sonner";
import { IngestTokens } from "../components/ingest-tokens";
import { LogoutAll } from "../components/logout-all";
import { PageHeader } from "../components/page";
import { PulsoidToken } from "../components/pulsoid-token";
import { TimezoneSelect } from "../components/timezone-select";
import { Button } from "../components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardFooter,
  CardHeader,
  CardTitle,
} from "../components/ui/card";
import { Input } from "../components/ui/input";
import { Label } from "../components/ui/label";
import { RadioCard, RadioGroup } from "../components/ui/radio-group";
import { Skeleton } from "../components/ui/skeleton";
import { UserAvatar } from "../components/user-avatar";
import { getSelfUser, type HeartRateVisibility, updateUser } from "../lib/api";
import { CURRENT_USER_KEY, useCurrentUser } from "../lib/auth";

const SECTIONS = [
  { id: "profile", label: "プロフィール・公開範囲", icon: UserRound },
  { id: "pulsoid", label: "Pulsoid 連携", icon: Radio },
  { id: "ingest-tokens", label: "Ingest API トークン", icon: KeyRound },
  { id: "sessions", label: "ログイン中の端末", icon: MonitorSmartphone },
] as const;

export function SettingsPage() {
  const { data: currentUser } = useCurrentUser();
  const userId = currentUser?.id;
  const [searchParams] = useSearchParams();
  const oauthResult = searchParams.get("pulsoid");
  const { hash } = useLocation();

  useEffect(() => {
    document.title = "設定 | HR Monitor";
  }, []);

  // React Router does not scroll to #fragments; links like
  // /settings#ingest-tokens (from the onboarding card) rely on this.
  useEffect(() => {
    if (!hash) return;
    const el = document.getElementById(hash.slice(1));
    if (el)
      requestAnimationFrame(() =>
        el.scrollIntoView({ behavior: "smooth", block: "start" }),
      );
  }, [hash]);

  if (!userId) return null;

  return (
    <div>
      <PageHeader
        title="設定"
        description="プロフィール・心拍データの送信元・ログイン中の端末を管理します"
      />
      <div className="grid gap-8 lg:grid-cols-[13rem_1fr]">
        <nav aria-label="設定の項目" className="hidden lg:block">
          <ul className="sticky top-20 space-y-0.5">
            {SECTIONS.map((s) => (
              <li key={s.id}>
                <a
                  href={`#${s.id}`}
                  className="flex items-center gap-2 rounded-md px-3 py-2 text-sm text-muted-foreground transition-colors hover:bg-white/[0.04] hover:text-foreground"
                >
                  <s.icon className="size-4" aria-hidden="true" />
                  {s.label}
                </a>
              </li>
            ))}
          </ul>
        </nav>

        <div className="min-w-0 space-y-6">
          <ProfileSection />

          <SettingsCard
            id="pulsoid"
            icon={<Radio />}
            title="Pulsoid 連携"
            description="Pulsoid アプリで計測中の心拍数をリアルタイムに受信します。"
          >
            <PulsoidToken oauthResult={oauthResult} />
          </SettingsCard>

          <SettingsCard
            id="ingest-tokens"
            icon={<KeyRound />}
            title="Ingest API トークン"
            description={
              <>
                自前のクライアントから{" "}
                <code className="text-zinc-300">
                  POST /api/ingest/heart-rates
                </code>{" "}
                に心拍数を送信するためのトークンです。
                <code className="text-zinc-300">
                  Authorization: Bearer &lt;token&gt;
                </code>{" "}
                ヘッダで送信してください。
              </>
            }
          >
            <IngestTokens />
          </SettingsCard>

          <SettingsCard
            id="sessions"
            icon={<MonitorSmartphone />}
            title="ログイン中の端末"
            description="このアカウントでログインしているすべての端末からログアウトします。"
          >
            <LogoutAll />
          </SettingsCard>
        </div>
      </div>
    </div>
  );
}

function SettingsCard({
  id,
  icon,
  title,
  description,
  children,
  footer,
}: {
  id: string;
  icon: ReactNode;
  title: string;
  description?: ReactNode;
  children: ReactNode;
  footer?: ReactNode;
}) {
  return (
    <Card id={id} className="scroll-mt-20">
      <CardHeader className="justify-start gap-3">
        <span className="flex size-9 shrink-0 items-center justify-center rounded-lg border bg-white/[0.03] text-muted-foreground [&_svg]:size-4">
          {icon}
        </span>
        <div className="min-w-0 flex-1">
          <CardTitle>{title}</CardTitle>
          {description && <CardDescription>{description}</CardDescription>}
        </div>
      </CardHeader>
      <CardContent>{children}</CardContent>
      {footer && <CardFooter className="justify-end">{footer}</CardFooter>}
    </Card>
  );
}

function ProfileSection() {
  const queryClient = useQueryClient();
  const { data: user } = useQuery({
    queryKey: ["self-user"],
    queryFn: () => getSelfUser(),
  });

  const [editName, setEditName] = useState("");
  const [editTimezone, setEditTimezone] = useState("");
  const [editVisibility, setEditVisibility] =
    useState<HeartRateVisibility>("group_default");

  useEffect(() => {
    if (user) {
      setEditName(user.display_name);
      setEditTimezone(user.timezone);
      setEditVisibility(user.heart_rate_visibility);
    }
  }, [user]);

  const updateMutation = useMutation({
    mutationFn: (data: {
      display_name?: string;
      timezone?: string;
      heart_rate_visibility?: HeartRateVisibility;
    }) => updateUser(data),
    onSuccess: () => {
      queryClient.invalidateQueries({ queryKey: ["self-user"] });
      queryClient.invalidateQueries({ queryKey: ["users"] });
      // The top bar reads the display name from this query.
      queryClient.invalidateQueries({ queryKey: CURRENT_USER_KEY });
      toast.success("プロフィールを保存しました");
    },
    onError: (e) =>
      toast.error("保存できませんでした", { description: e.message }),
  });

  const hasChanges =
    !!user &&
    (editName !== user.display_name ||
      editTimezone !== user.timezone ||
      editVisibility !== user.heart_rate_visibility);
  const nameInvalid = !editName.trim() || [...editName.trim()].length > 50;

  const save = () =>
    updateMutation.mutate({
      display_name: editName.trim(),
      timezone: editTimezone,
      heart_rate_visibility: editVisibility,
    });

  return (
    <SettingsCard
      id="profile"
      icon={<UserRound />}
      title="プロフィール・公開範囲"
      description="表示名・タイムゾーンと、心拍データを誰に見せるかを設定します。"
      footer={
        <>
          {hasChanges && (
            <Button
              variant="ghost"
              onClick={() => {
                if (!user) return;
                setEditName(user.display_name);
                setEditTimezone(user.timezone);
                setEditVisibility(user.heart_rate_visibility);
              }}
            >
              元に戻す
            </Button>
          )}
          <Button
            onClick={save}
            disabled={!hasChanges || updateMutation.isPending || nameInvalid}
          >
            {updateMutation.isPending && (
              <Loader2 className="animate-spin" aria-hidden="true" />
            )}
            {updateMutation.isPending ? "保存中..." : "保存"}
          </Button>
        </>
      }
    >
      {!user ? (
        <div className="space-y-4">
          <Skeleton className="h-9 w-full" />
          <Skeleton className="h-9 w-full" />
          <Skeleton className="h-28 w-full" />
        </div>
      ) : (
        <form
          className="grid gap-5"
          onSubmit={(e) => {
            e.preventDefault();
            if (hasChanges && !nameInvalid) save();
          }}
        >
          <div className="grid gap-5 sm:grid-cols-2">
            <div className="grid gap-2">
              <Label htmlFor="profile-name">表示名</Label>
              <div className="flex items-center gap-2">
                <UserAvatar
                  src={user.avatar_url}
                  name={editName || user.display_name}
                  size="md"
                />
                <Input
                  id="profile-name"
                  value={editName}
                  onChange={(e) => setEditName(e.target.value)}
                  maxLength={50}
                  aria-invalid={nameInvalid || undefined}
                />
              </div>
            </div>
            <div className="grid gap-2">
              <Label htmlFor="profile-timezone">タイムゾーン</Label>
              <TimezoneSelect
                id="profile-timezone"
                value={editTimezone}
                onChange={setEditTimezone}
              />
            </div>
          </div>

          <fieldset className="grid gap-2">
            <legend className="mb-2 text-sm font-medium text-secondary-foreground">
              心拍データの公開範囲
            </legend>
            <RadioGroup
              value={editVisibility}
              onValueChange={(v) => setEditVisibility(v as HeartRateVisibility)}
              className="sm:grid-cols-2"
              aria-label="心拍データの公開範囲"
            >
              <RadioCard value="group_default">
                <span className="flex items-center gap-1.5 text-sm font-medium">
                  <Eye
                    className="size-4 text-muted-foreground"
                    aria-hidden="true"
                  />
                  グループごとの設定に従う
                </span>
                <span className="mt-1 block text-xs text-muted-foreground">
                  所属するグループごとの共有設定に従って公開します。
                </span>
              </RadioCard>
              <RadioCard value="private">
                <span className="flex items-center gap-1.5 text-sm font-medium">
                  <EyeOff
                    className="size-4 text-muted-foreground"
                    aria-hidden="true"
                  />
                  非公開
                </span>
                <span className="mt-1 block text-xs text-muted-foreground">
                  グループの設定にかかわらず、自分だけが閲覧できます。
                </span>
              </RadioCard>
            </RadioGroup>
          </fieldset>
        </form>
      )}
    </SettingsCard>
  );
}
