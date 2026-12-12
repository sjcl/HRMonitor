import { useEffect } from "react";
import { GroupsListView } from "../components/groups-list-view";

export function GroupsPage() {
  useEffect(() => {
    document.title = "共有グループ | HR Monitor";
  }, []);
  return <GroupsListView />;
}
