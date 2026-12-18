// The Arrange window: one desk's arrangement, edited and then saved (to
// that desk, or as a new desk), or discarded. Opened from Settings →
// Keyboard and Mouse (Arrange…, or a desk's menu). It follows the app's
// state like the main window.

import { useEffect, useState } from "react";
import { api, inTauri } from "../api";
import { TextDialog } from "../components/Modal";
import { ScreenLayout, deskLabel } from "../components/ScreenLayout";
import type { Screen, Snapshot } from "../types";

/** The arrangement as saved, for comparing with the draft. */
const key = (ss: Screen[]) => JSON.stringify([...ss].sort((a, b) => a.device.localeCompare(b.device)).map((s) => [s.device, s.x, s.y]));

export function ArrangeWindow() {
  const [snap, setSnap] = useState<Snapshot | null>(null);
  const [error, setError] = useState<string | null>(null);
  // The canvas takes the window's height, less the title, the buttons and
  // padding.
  const [height, setHeight] = useState(window.innerHeight);
  useEffect(() => {
    const on = () => setHeight(window.innerHeight);
    window.addEventListener("resize", on);
    return () => window.removeEventListener("resize", on);
  }, []);
  // The desk arranged: the one asked for, else the one in use.
  const [desk, setDesk] = useState<string | null>(new URLSearchParams(location.search).get("desk"));
  useEffect(() => {
    api.state().then(setSnap).catch((e) => setError(String(e)));
    const off = api.onState(setSnap);
    const offDesk = api.onArrangeDesk((d) => { setDesk(d); setDraft(null); });
    return () => { off.then((f) => f()); offDesk.then((f) => f()); };
  }, []);
  const desks = snap?.keyboardMouse.desks ?? [];
  const shown = desks.find((d) => d.id === desk) ?? desks.find((d) => d.active);
  const saved = shown ? shown.screens : snap?.keyboardMouse.screens ?? [];
  // The edits, until saved or discarded (none: the desk as saved).
  const [draft, setDraft] = useState<Screen[] | null>(null);
  const screens = draft ?? saved;
  const changed = draft !== null && key(draft) !== key(saved);
  const [saveAs, setSaveAs] = useState(false);

  const close = async () => {
    if (!inTauri) return window.close();
    const { getCurrentWindow } = await import("@tauri-apps/api/window");
    await getCurrentWindow().close();
  };
  const fail = (e: unknown) => setError(String(e));
  /** Places the draft's screens in `id` (none: the desk in use), and takes
   *  out those no longer in it. */
  const apply = async (id: string | undefined, from: Screen[]) => {
    for (const s of screens) {
      const was = from.find((x) => x.device === s.device);
      if (!was || was.x !== s.x || was.y !== s.y) await api.placeScreen(s.device, { x: s.x, y: s.y }, id);
    }
    for (const s of from) if (!screens.some((x) => x.device === s.device)) await api.placeScreen(s.device, null, id);
  };
  const save = () => apply(shown?.id, saved).then(close).catch(fail);
  const taken = (name: string) =>
    desks.some((d) => d.name.toLowerCase() === name.toLowerCase()) ? "A desk with this name exists" : null;
  const saveAsNew = (name: string) => {
    setSaveAs(false);
    api.newDesk(name).then((id) => apply(id, [])).then(close).catch(fail);
  };

  return (
    <div className="arrange-window">
      {snap && shown && <h2 className="arrange-title">{deskLabel(shown, snap.peers)}</h2>}
      {snap
        ? <ScreenLayout snap={snap} desk={shown?.id} fail={fail} height={Math.max(240, height - 152)}
            draft={{ screens, set: setDraft }} />
        : <div className="placeholder">{error ?? "Loading…"}</div>}
      {error && snap && <div className="hint" style={{ padding: "0 16px" }}>{error}</div>}
      <div className="foot">
        <button className="btn" onClick={() => close().catch(fail)}>Cancel</button>
        <button className="btn" disabled={!screens.length} onClick={() => setSaveAs(true)}>Save As…</button>
        <button className="btn primary" disabled={!changed} onClick={save}>Save</button>
      </div>
      {saveAs && (
        <TextDialog title="Save Desk As" label="Name" initial="" okLabel="Save" validate={taken}
          onOk={saveAsNew} onClose={() => setSaveAs(false)} />
      )}
    </div>
  );
}
