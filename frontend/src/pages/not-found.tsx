import { Link } from "react-router";
import { CenterCard, EcgLine } from "../components/brand";
import { Button } from "../components/ui/button";

export function NotFoundPage() {
  return (
    <CenterCard className="text-center">
      <p className="text-5xl font-semibold tracking-tighter text-zinc-500 tabular-nums">
        404
      </p>
      <EcgLine className="mt-4 opacity-40 grayscale" />
      <h1 className="mt-4 text-lg font-semibold">ページが見つかりません</h1>
      <p className="mt-1 text-sm text-muted-foreground">
        URL が間違っているか、ページが移動した可能性があります。
      </p>
      <Button asChild className="mt-6 w-full">
        <Link to="/me">マイ心拍へ戻る</Link>
      </Button>
    </CenterCard>
  );
}
