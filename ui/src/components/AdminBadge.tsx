import type { AccountState } from "../types";

/** The account (by ID, or a `person:<id>` conversation key). */
function idOf(who: number | string): number {
  return typeof who === "number" ? who : who.startsWith("person:") ? Number(who.slice(7)) : NaN;
}

/** One of the server's Owners: whom to reach out to, and never blocked. */
export function isOwner(a: AccountState, who: number | string): boolean {
  const id = idOf(who);
  return a.owners.some((x) => x.accountId === id);
}

/** Shown with the Admin badge: an Owner, or an Admin of an organization
 *  both accounts belong to. */
export function isAdmin(a: AccountState, who: number | string): boolean {
  const id = idOf(who);
  return isOwner(a, id) || a.contacts.some((c) => c.accountId === id && c.admin);
}

/** Shown next to an Admin's username: whom to reach out to. */
export function AdminBadge() {
  return <span className="admin-badge" title="Admin">admin</span>;
}
