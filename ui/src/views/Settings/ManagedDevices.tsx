// The Managed Devices page.

import { CaretRightIcon, TerminalWindowIcon } from "@phosphor-icons/react";
import type { Shell } from "../../App";
import { Page } from "./Page";

/** To an admin: every managed device on the server, as name@sponsor. */
export function ManagedDevices({ shell }: { shell: Shell }) {
  const list = shell.snap.account.managed;
  return (
    <Page shell={shell} title="Managed Devices">
      {list.length === 0 ? <div className="hint">None</div> : list.map((d) => (
        <div key={d.key} className="set clickable" onClick={() => shell.open({ kind: "managedCaps", key: d.key })}>
          <TerminalWindowIcon size={18} />
          <div className="lbl">{d.name}<span className="faint">@{d.sponsor}</span></div>
          <div className="val">{d.online ? "Online" : "Offline"}</div>
          <CaretRightIcon size={15} color="var(--faint)" />
        </div>
      ))}
    </Page>
  );
}
