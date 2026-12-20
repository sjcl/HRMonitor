import { type HeartRateZoneSettings, windowParam } from "./api";
import {
  fetchJson,
  fetchJsonWithHeaders,
  jsonBody,
  RESULT_TRUNCATED_HEADER,
} from "./http";

// --- Types ---

export interface GroupMemberPreview {
  user_id: string;
  display_name: string;
  avatar_url: string | null;
}

export interface GroupListItem {
  id: string;
  name: string | null;
  display_name: string | null;
  member_count: number;
  my_sharing: boolean;
  my_role: string;
  invite_policy: string;
  member_previews: GroupMemberPreview[];
  created_at: number;
}

export interface GroupMemberInfo {
  user_id: string;
  display_name: string;
  avatar_url: string | null;
  role: string;
  sharing: boolean;
  heart_rate_zones: HeartRateZoneSettings | null;
}

export interface GroupDetail {
  id: string;
  name: string | null;
  display_name: string | null;
  invite_policy: string;
  my_sharing: boolean;
  my_role: string;
  members: GroupMemberInfo[];
  created_at: number;
}

export interface InviteListItem {
  id: string;
  created_by: string;
  created_by_name: string;
  expires_at: number;
  max_uses: number | null;
  use_count: number;
  created_at: number;
}

/**
 * Only returned for invites the caller can use, or when they are already an
 * active member. Otherwise the server answers 410 (revoked / expired / usage
 * limit reached) or 403 (addressed to someone else) and discloses nothing.
 */
export interface InviteInfo {
  group_id: string;
  group_name: string | null;
  group_display_name: string | null;
  inviter_name: string;
  expires_at: number;
  already_member: boolean;
}

export interface CreateInviteResponse {
  id: string;
  token: string;
  expires_at: number;
}

export interface AcceptInviteResponse {
  group_id: string;
}

export interface GroupHeartRateRecord {
  user_id: string;
  bpm: number;
  timestamp: number;
}

export interface GroupMinuteStats {
  user_id: string;
  timestamp: number;
  avg_bpm: number;
  min_bpm: number;
  max_bpm: number;
  sample_count: number;
}

// --- Helpers ---

export function formatGroupDisplayName(
  displayName: string | null,
  name: string | null,
  memberCount: number,
): string {
  if (!name && memberCount === 2 && displayName) {
    return `${displayName}さんとの共有`;
  }
  return displayName ?? "空のグループ";
}

// --- API functions ---

export function getGroups() {
  return fetchJson<GroupListItem[]>("/api/groups");
}

export function createGroup(data: { name?: string; invite_policy?: string }) {
  return fetchJson<GroupDetail>("/api/groups", jsonBody("POST", data));
}

export function getGroup(id: string) {
  return fetchJson<GroupDetail>(`/api/groups/${id}`);
}

export function updateGroup(
  id: string,
  data: { name?: string; invite_policy?: string },
) {
  return fetchJson<GroupDetail>(`/api/groups/${id}`, jsonBody("PATCH", data));
}

export function deleteGroup(id: string) {
  return fetchJson<void>(`/api/groups/${id}`, { method: "DELETE" });
}

export function updateMyMembership(groupId: string, sharing: boolean) {
  return fetchJson<void>(
    `/api/groups/${groupId}/members/me`,
    jsonBody("PATCH", { sharing }),
  );
}

export function leaveGroup(groupId: string) {
  return fetchJson<void>(`/api/groups/${groupId}/members/me`, {
    method: "DELETE",
  });
}

export function createInvite(
  groupId: string,
  data: {
    expires_in_hours?: number;
    max_uses?: number;
    target_user_id?: string;
  },
) {
  return fetchJson<CreateInviteResponse>(
    `/api/groups/${groupId}/invites`,
    jsonBody("POST", data),
  );
}

export function listInvites(groupId: string) {
  return fetchJson<InviteListItem[]>(`/api/groups/${groupId}/invites`);
}

export function revokeInvite(groupId: string, inviteId: string) {
  return fetchJson<void>(`/api/groups/${groupId}/invites/${inviteId}`, {
    method: "DELETE",
  });
}

export function getInviteInfo(token: string) {
  return fetchJson<InviteInfo>(`/api/invites/${token}`);
}

export function acceptInvite(token: string, sharing: boolean = true) {
  return fetchJson<AcceptInviteResponse>(
    `/api/invites/${token}/accept`,
    jsonBody("POST", { sharing }),
  );
}

/**
 * Raw group samples. The server caps the result (newest rows kept) and sets
 * `X-Result-Truncated` when it had to drop older ones.
 */
export async function getGroupHeartRates(
  groupId: string,
  period: string,
  to?: number,
): Promise<{ records: GroupHeartRateRecord[]; truncated: boolean }> {
  const { data, headers } = await fetchJsonWithHeaders<GroupHeartRateRecord[]>(
    `/api/groups/${groupId}/heart-rates?period=${period}${windowParam(to)}`,
  );
  return {
    records: data,
    truncated: headers.get(RESULT_TRUNCATED_HEADER) === "true",
  };
}

export function getGroupMinuteStats(
  groupId: string,
  period: string,
  to?: number,
) {
  return fetchJson<GroupMinuteStats[]>(
    `/api/groups/${groupId}/heart-rates/minute-stats?period=${period}${windowParam(to)}`,
  );
}
