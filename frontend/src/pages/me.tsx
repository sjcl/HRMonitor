import { UserDetailView } from "../components/user-detail-view";
import { LiveHeroSkeleton } from "../components/live-hero-card";
import { useCurrentUser } from "../lib/auth";
import { useEffect } from "react";

export function MePage() {
  const { data: user } = useCurrentUser();

  useEffect(() => {
    document.title = "マイ心拍 | HR Monitor";
  }, []);

  return user ? <UserDetailView userId={user.id} /> : <LiveHeroSkeleton />;
}
