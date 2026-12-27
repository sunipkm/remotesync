// The Network page.

import type { Shell } from "../../App";
import type { Transport } from "../../types";
import { Seg } from "../../components/Bits";
import { Page, useDraft, Row } from "./Page";

export function Network({ shell }: { shell: Shell }) {
  const portOk = (p: number) => Number.isInteger(p) && p >= 1 && p <= 65535;
  const d = useDraft(shell, (s) => portOk(s.port));
  return (
    <Page shell={shell} title="Network" edit={d}>
      <Row label="Port" hint={portOk(d.s.port) ? "Takes effect after a restart." : "A number from 1 to 65535."}>
        <input value={Number.isFinite(d.s.port) && d.s.port > 0 ? d.s.port : ""} style={{ width: 96 }} inputMode="numeric"
          className={portOk(d.s.port) ? "" : "invalid"} aria-label="Port"
          onChange={(e) => d.set("port", Number(e.target.value.replace(/\D/g, "").slice(0, 5)))} />
      </Row>
      <Row label="Local Connection">
        <Seg<Transport> value={d.s.transport} options={[["auto", "Automatic"], ["quic", "UDP only"], ["tcp", "TCP only"]]} label="Local Connection"
          set={(v) => d.set("transport", v)} />
      </Row>
      <Row label="Server">
        <div className="val">{shell.snap.account.status === "online" ? <><span className="ok">●</span> Connected</> : shell.snap.account.status === "connecting" ? "Connecting…" : "Unreachable"}</div>
      </Row>
    </Page>
  );
}
