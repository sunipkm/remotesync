// What the settings pages are made of: the frame, the edited settings, a row.

import { useEffect, useState, type ReactNode } from "react";
import { ArrowLeftIcon } from "@phosphor-icons/react";
import { api } from "../../api";
import type { Shell } from "../../App";
import type { Settings } from "../../types";

/** A page's frame: ← (one column), its title, and Save/Revert while edited. */
export function Page({ shell, title, children, edit }: { shell: Shell; title: string; children: ReactNode; edit?: ReturnType<typeof useDraft> }) {
  return (
    <div className="main-col">
      <div className="pane-head" data-tauri-drag-region>
        {shell.columns === "one" && <button className="btn round" title="Back" aria-label="Back" onClick={shell.back}><ArrowLeftIcon size={17} /></button>}
        <h2>{title}</h2>
        {edit?.dirty && (
          <div className="save-bar">
            <button className="btn" disabled={edit.saving} onClick={edit.revert}>Revert</button>
            <button className="btn primary" disabled={!edit.valid || edit.saving} onClick={edit.save}>{edit.saving ? "Saving…" : "Save"}</button>
          </div>
        )}
      </div>
      <div className="info-scroll" style={{ paddingBottom: 18 }}>{children}</div>
    </div>
  );
}

/** Settings edited on a page: saved together, and asked about on leaving. */
export function useDraft(shell: Shell, valid: (s: Settings) => boolean = () => true) {
  const { snap } = shell;
  const [s, setS] = useState<Settings>(snap.settings);
  const [saving, setSaving] = useState(false);
  const dirty = JSON.stringify(s) !== JSON.stringify(snap.settings);
  useEffect(() => {
    shell.setLeaveGuard(dirty ? () => api.confirm("Changes to settings have not been saved.", "Discard changes?", "Discard") : null);
    return () => shell.setLeaveGuard(null);
  }, [dirty]); // eslint-disable-line react-hooks/exhaustive-deps
  const save = async () => {
    setSaving(true);
    try {
      await api.saveSettings({ ...s, name: s.name.trim() });
      shell.toast("Settings saved");
    } catch (e) {
      shell.fail(e);
    } finally {
      setSaving(false);
    }
  };
  return {
    s, dirty, saving, valid: valid(s), save,
    set: <K extends keyof Settings>(k: K, v: Settings[K]) => setS({ ...s, [k]: v }),
    revert: () => setS(snap.settings),
    setAll: setS,
  };
}

export const Row = ({ label, children, hint }: { label: ReactNode; children: ReactNode; hint?: ReactNode }) => (
  <>
    <div className="set"><div className="lbl">{label}</div>{children}</div>
    {hint && <div className="hint" style={{ marginTop: -6 }}>{hint}</div>}
  </>
);
