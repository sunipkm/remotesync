// The Remote Access page.

import { useEffect, useState } from "react";
import { api } from "../../api";
import type { Shell } from "../../App";
import type { LoginScreenState } from "../../types";
import { CollaboratorAccess } from "../../components/CollaboratorAccess";
import { Seg, Switch } from "../../components/Bits";
import { Page, Row } from "./Page";

/** Other devices reaching this one: ssh and tunnels, collaborators, and
 *  the login screen. */
export function RemoteAccess({ shell }: { shell: Shell }) {
  const t = shell.snap.tunnel;
  const [login, setLogin] = useState<LoginScreenState | null>(null);
  useEffect(() => { api.loginScreenState().then(setLogin).catch(() => setLogin(null)); }, []);
  return (
    <Page shell={shell} title="Remote Access">
      <div className="sect">SSH and Tunnels</div>
      <Row label="SSH and Tunnels" hint={t.allow ? undefined : "Permits your devices to access this device over SSH."}>
        <Switch on={t.allow} label="SSH and Tunnels" set={(v) => api.setTunnelAllow(v).catch(shell.fail)} />
      </Row>
      {t.allow && <>
        <Row label="Listening Ports" hint="Your devices may connect to services on these ports.">
          <PortList shell={shell} listen={false} now={t.connect} />
        </Row>
        <Row label="Incoming Ports" hint="Access services on a remote device bound to an incoming port.">
          <PortList shell={shell} listen now={t.listen} />
        </Row>
      </>}
      <Row label="SSH Entries" hint="Devices configured as SSH hosts with <name>.rs.internal.">
        <button className="btn" onClick={async () => {
          try { shell.toast(await api.writeSshConfig()); } catch (e) { shell.fail(e); }
        }}>Set Up</button>
      </Row>
      <CollaboratorAccess shell={shell} id={shell.snap.me.id} online />
      {login && (login.available || login.on) && <>
        <div className="sect">Login Screen</div>
          <Row label="Type at the login screen" hint={login.on && !login.mine
            ? `Enabled by ${login.owner}. Only ${login.owner} may disable it.`
            : "The account's other devices may type at the login screen before any user logs in."}>
            <Switch on={login.on} disabled={login.on && !login.mine} label="Type at the login screen" set={async (v) => {
              try {
                shell.toast(await api.setLoginScreen(v));
                setLogin(await api.loginScreenState());
              } catch (e) { shell.fail(e); }
            }} />
          </Row>
      </>}
    </Page>
  );
}

/** A port list: None, Any, or ports and ranges ("22, 5432, 8000-8100",
 *  udp/53 for UDP), saved as it's set. */
function PortList({ shell, listen, now }: { shell: Shell; listen: boolean; now: string[] }) {
  const mode = now.length === 0 ? "none" : now.length === 1 && now[0] === "any" ? "any" : "list";
  const [chosen, setChosen] = useState<"none" | "any" | "list">(mode);
  const [text, setText] = useState(mode === "list" ? now.join(", ") : "");
  useEffect(() => {
    setChosen(mode);
    if (mode === "list") setText(now.join(", "));
  }, [mode, now.join(",")]); // eslint-disable-line react-hooks/exhaustive-deps
  const save = (v: string) => api.setTunnelPorts(listen, v).catch(shell.fail);
  return (
    <div className="vstack" style={{ gap: 6, alignItems: "flex-end" }}>
      <Seg<"none" | "any" | "list"> value={chosen} label={listen ? "Incoming Ports" : "Listening Ports"}
        options={[["none", "None"], ["any", "Any"], ["list", "Selection"]]}
        set={(v) => { setChosen(v); if (v !== "list") save(v); else if (text.trim()) save(text); }} />
      {chosen === "list" && (
        <input value={text} placeholder="22, 5432, 8000-8100" style={{ width: 200 }}
          aria-label={listen ? "Incoming Ports" : "Listening Ports"}
          onChange={(e) => setText(e.target.value)}
          onBlur={() => { if (text.trim()) save(text); }}
          onKeyDown={(e) => { if (e.key === "Enter") (e.target as HTMLInputElement).blur(); }} />
      )}
    </div>
  );
}
