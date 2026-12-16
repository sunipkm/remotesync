// The Privacy & Security notice: a banner on the chat list until accepted
// (again when its text changes, see lib/notice.ts), and a sheet: the
// general points, this computer's system, then the others, folded.
import { useState } from "react";
import { CaretDownIcon, CaretRightIcon, ShieldCheckIcon } from "@phosphor-icons/react";
import { GENERAL, SYSTEMS, noticeSeen, setNoticeSeen, type Item, type System } from "../lib/notice";
import { Modal } from "./Modal";

/** **bold** and *italic*, nothing else. */
function Text({ s }: { s: string }) {
  const parts = s.split(/(\*\*[^*]+\*\*|\*[^*]+\*)/g);
  return <>{parts.map((p, i) => p.startsWith("**") ? <b key={i}>{p.slice(2, -2)}</b> : p.startsWith("*") ? <i key={i}>{p.slice(1, -1)}</i> : p)}</>;
}

function Items({ items }: { items: Item[] }) {
  return (
    <ul className="notice-list">
      {items.map((it, i) => typeof it === "string"
        ? <li key={i}><Text s={it} /></li>
        : <li key={i}><Text s={it[0]} /><ul>{it[1].map((x, j) => <li key={j}><Text s={x} /></li>)}</ul></li>)}
    </ul>
  );
}

/** The banner, while the notice isn't accepted here. */
export function PrivacyBanner({ system }: { system?: System }) {
  const [seen, setSeen] = useState(noticeSeen);
  const [open, setOpen] = useState(false);
  if (seen) return null;
  return (
    <>
      <div className="banner accent" onClick={() => setOpen(true)}>
        <ShieldCheckIcon size={18} />
        <div className="grow truncate"><b style={{ fontWeight: 500 }}>Privacy & Security</b></div>
      </div>
      {open && <PrivacySheet system={system} close={() => setOpen(false)} accept={() => { setNoticeSeen(); setSeen(true); setOpen(false); }} />}
    </>
  );
}

export function PrivacySheet({ system, close, accept }: { system?: System; close: () => void; accept: () => void }) {
  const [shown, setShown] = useState<string | null>(null);
  const here = SYSTEMS.find((s) => s.system === system);
  const others = SYSTEMS.filter((s) => s !== here);
  return (
    <Modal onClose={close} sheet height="86vh">
      <h2>Privacy & Security</h2>
      <div className="notice-scroll">
        <Items items={GENERAL} />
        {here && <>
          <div className="sect">{here.title}</div>
          <Items items={here.items} />
        </>}
        <div className="sect">{here ? "Other systems" : "Systems"}</div>
        {others.map((s) => (
          <div key={s.system}>
            <button className="notice-row" aria-expanded={shown === s.system} onClick={() => setShown(shown === s.system ? null : s.system)}>
              {shown === s.system ? <CaretDownIcon size={14} /> : <CaretRightIcon size={14} />}{s.title}
            </button>
            {shown === s.system && <Items items={s.items} />}
          </div>
        ))}
      </div>
      <div className="actions">
        <button className="btn primary" onClick={accept}>Accept</button>
      </div>
    </Modal>
  );
}
