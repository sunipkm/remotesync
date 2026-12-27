// The Chat page.

import { useEffect, useState } from "react";
import { api } from "../../api";
import type { Shell } from "../../App";
import { Switch } from "../../components/Bits";
import { bytes } from "../../lib/format";
import { Page, useDraft, Row } from "./Page";

function ChatStorage() {
  const [use, setUse] = useState<{ messages: number; attachments: number } | null>(null);
  const [error, setError] = useState(false);
  useEffect(() => { api.chatStorage().then(setUse).catch(() => setError(true)); }, []);
  if (!use && !error) return null;
  return (
    <Row label="Space Used" hint={use ? `Messages ${bytes(use.messages)} · received attachments ${bytes(use.attachments)}` : undefined}>
      <div className="val">{use ? bytes(use.messages + use.attachments) : "Could not be measured"}</div>
    </Row>
  );
}

export function Chat({ shell }: { shell: Shell }) {
  const d = useDraft(shell);
  return (
    <Page shell={shell} title="Chat" edit={d}>
      <Row label="Read Receipts">
        <Switch on={d.s.readReceipts} set={(v) => d.set("readReceipts", v)} label="Read Receipts" />
      </Row>
      <Row label="Keep messages" hint="Older messages are deleted on this device only.">
        <select value={d.s.chatKeepDays} aria-label="Keep messages" onChange={(e) => d.set("chatKeepDays", Number(e.target.value))}>
          <option value={0}>Forever</option>
          <option value={365}>1 year</option>
          <option value={90}>90 days</option>
          <option value={30}>30 days</option>
        </select>
      </Row>
      <ChatStorage />
    </Page>
  );
}
