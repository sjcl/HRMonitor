import { useEffect } from "react";
import { GroupsListView } from "../components/groups-list-view";
import { pageTitle } from "../lib/brand";

export function GroupsPage() {
  useEffect(() => {
    document.title = pageTitle("共有グループ");
  }, []);
  return <GroupsListView />;
}
