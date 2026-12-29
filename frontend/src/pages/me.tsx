import { useEffect } from "react";
import { LiveHeroSkeleton } from "../components/live-hero-card";
import { UserDetailView } from "../components/user-detail-view";
import { useCurrentUser } from "../lib/auth";
import { pageTitle } from "../lib/brand";

export function MePage() {
  const { data: user } = useCurrentUser();

  useEffect(() => {
    document.title = pageTitle("マイ心拍");
  }, []);

  return user ? <UserDetailView userId={user.id} /> : <LiveHeroSkeleton />;
}
