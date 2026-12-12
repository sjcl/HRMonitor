import { Link, useParams, useSearchParams } from "react-router";
import { ArrowLeft } from "lucide-react";
import { UserDetailView } from "../components/user-detail-view";

const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function UserDetailPage() {
  const { id } = useParams<{ id: string }>();
  const [searchParams] = useSearchParams();

  // `from` only ever drives a back link, but it still goes into an href, so it
  // is validated rather than interpolated as-is.
  const fromGroup = searchParams.get("from");
  const isValidGroup = fromGroup !== null && UUID_RE.test(fromGroup);
  const backHref = isValidGroup ? `/groups/${fromGroup}` : "/groups";
  const backLabel = isValidGroup ? "グループに戻る" : "共有グループ一覧に戻る";

  if (!id) return null;

  return (
    <div>
      <Link
        to={backHref}
        className="mb-4 inline-flex items-center gap-1.5 rounded-md text-sm text-muted-foreground transition-colors outline-none hover:text-foreground focus-visible:ring-2 focus-visible:ring-ring"
      >
        <ArrowLeft className="size-4" aria-hidden="true" />
        {backLabel}
      </Link>
      <UserDetailView userId={id} />
    </div>
  );
}
