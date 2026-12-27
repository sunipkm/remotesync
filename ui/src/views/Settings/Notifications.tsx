// The Notifications page, and its line in the list of sections.

import { api } from "../../api";
import type { Shell } from "../../App";
import type { NotificationSettings } from "../../types";
import { conversations } from "../../lib/convos";
import { mutedUntil } from "../../components/Modal";
import { isOwner } from "../../components/AdminBadge";
import { Switch } from "../../components/Bits";
import { Page, useDraft, Row } from "./Page";

/** The Notifications card's line: on or off, and what stays when off. */
export function notificationsSummary(n: NotificationSettings): string {
  if (!n.enabled) return "Off · calls, file offers and new devices only";
  const parts = ["On", ...(n.sound ? [] : ["sound off"]), ...(n.ring ? [] : ["calls do not ring here"])];
  return parts.join(" · ");
}

export function Notifications({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  const n = d.s.notifications;
  const set = (key: keyof NotificationSettings) => (v: boolean) => d.set("notifications", { ...n, [key]: v });
  const sw = (key: keyof NotificationSettings, label: string, hint?: string) => (
    <Row label={label} hint={hint}>
      <Switch on={n[key]} set={set(key)} label={label} />
    </Row>
  );
  const { snap } = shell;
  const orgs = snap.account.orgs;
  const names = new Map(conversations(snap).map((c) => [c.key, c.name]));
  const muted = Object.entries(snap.muted ?? {});
  return (
    <Page shell={shell} title="Notifications" edit={d}>
      <div className="sect">On This Device</div>
      {sw("enabled", "Notifications", "When disabled, only calls, file offers and new devices on the account notify.")}
      {sw("showText", "Show Message Text", "When disabled, notifications show the sender without the message text.")}
      {sw("sound", "Sound", "Notifications play the system's notification sound.")}
      {sw("inFront", "When the App Is in Front", "System notifications are also shown while the window is in front.")}
      <div className="sect">Messages</div>
      {sw("people", "People")}
      {sw("myDevices", "My Devices")}
      {muted.length > 0 && <>
        <div className="sect">Muted Chats</div>
        {muted.map(([key, until]) => (
          <Row key={key} label={names.get(key) ?? key} hint={mutedUntil(until)}>
            <button className="btn small" onClick={() => api.mute(key, null).catch(shell.fail)}>Unmute</button>
          </Row>
        ))}
      </>}
      <div className="sect">Calls</div>
      {sw("ring", "Ring on This Device", "When disabled, calls ring only the account's other devices.")}
      <div className="sect">Files</div>
      {sw("transfers", "Finished Transfers", "File offers always notify. They expire after two minutes.")}
      <div className="sect">People and Organizations</div>
      {sw("collaboratorRequests", "Collaborator Requests")}
      {/* Approvers: an organization's Admins and Inviters, or the server's Owners. */}
      {(orgs.some((o) => o.admin || o.inviter) || (snap.account.id !== null && isOwner(snap.account, Number(snap.account.id))))
        && sw("invitationsToApprove", "Invitations to Approve")}
      {orgs.length > 0 && sw("invitationDecisions", "Decisions on Invitation Requests")}
      <div className="sect">Security</div>
      <div className="hint">Devices waiting to join the account and new sign-ins always notify.</div>
    </Page>
  );
}
