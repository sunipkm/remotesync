import type { AccountState } from "../types";

/** Whether the account (by ID, or a `person:<id>` conversation key) is
 *  tagged as one of the server's admins. */
export function isAdmin(a: AccountState, who: number | string): boolean {
  const id = typeof who === "number" ? who : who.startsWith("person:") ? Number(who.slice(7)) : NaN;
  return a.admins.some((x) => x.accountId === id);
}

/** Shown next to an admin's username: whom to reach out to about the server. */
export function AdminBadge() {
  return <span className="admin-badge" title="One of this server's admins">admin</span>;
}
