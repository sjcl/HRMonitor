import { useEffect } from "react";
import { LiveHeroSkeleton } from "../components/live-hero-card";
import { UserDetailView } from "../components/user-detail-view";
import { useCurrentUser } from "../lib/auth";

export function MePage() {
  const { data: user } = useCurrentUser();

  useEffect(() => {
    document.title = "マイ心拍 | HR Monitor";
  }, []);

  return user ? <UserDetailView userId={user.id} /> : <LiveHeroSkeleton />;
}
