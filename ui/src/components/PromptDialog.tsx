import { useState } from "react";
import { FileIcon, FolderSimpleIcon } from "@phosphor-icons/react";
import { api } from "../api";
import type { Prompt } from "../types";
import { bytes, plural } from "../lib/format";

/** Pair requests, outgoing pair confirmation, and offers from unpaired devices. */
export function PromptDialog({ prompt }: { prompt: Prompt }) {
  const [dest, setDest] = useState(prompt.kind === "offer" ? prompt.defaultDest : "");
  const answer = (accept: boolean) => api.answer(prompt.id, accept, prompt.kind === "offer" && accept ? dest : null);

  return (
    <div className="backdrop">
      <div className="modal" style={{ width: 440 }}>
        {prompt.kind === "pairIn" && (
          <>
            <h2>Pair with {prompt.peerName}?</h2>
            <div className="faint">Device ID {prompt.shortId}</div>
            <div className="code">{prompt.code}</div>
            <div className="dim">Confirm {prompt.peerName} shows the same code.</div>
            <div className="actions">
              <button className="btn" onClick={() => answer(false)}>Decline</button>
              <button className="btn primary" onClick={() => answer(true)}>Pair</button>
            </div>
          </>
        )}
        {prompt.kind === "pairOut" && (
          <>
            <h2>Pairing with {prompt.peerName}</h2>
            <div className="faint">Device ID {prompt.shortId}</div>
            <div className="code">{prompt.code}</div>
            <div className="dim">Confirm {prompt.peerName} shows the same code.</div>
            <div className="actions">
              <button className="btn" onClick={() => answer(false)}>Cancel</button>
              <button className="btn primary" onClick={() => answer(true)}>Codes Match</button>
            </div>
          </>
        )}
        {prompt.kind === "offer" && (
          <>
            <h2>Incoming from {prompt.peerName}</h2>
            <div className="faint">Not paired · {prompt.shortId} · code {prompt.code}</div>
            <div className="section">Items <span>{prompt.items.length}</span></div>
            <div className="body" style={{ maxHeight: 150 }}>
              {prompt.items.map((it) => (
                <div key={it} className="hstack" style={{ minHeight: 26 }}>
                  <FileIcon size={15} color="var(--faint)" /><span className="truncate">{it}</span>
                </div>
              ))}
            </div>
            <div className="dim">{plural(prompt.totalFiles, "file")} · {bytes(prompt.totalBytes)}</div>
            <div className="section">Save to</div>
            <div className="hstack">
              <FolderSimpleIcon size={16} color="var(--accent)" />
              <span className="grow truncate" title={dest}>{dest}</span>
              <button className="btn" onClick={async () => { const d = await api.pickFolder(dest); if (d) setDest(d); }}>Change…</button>
            </div>
            <div className="actions">
              <button className="btn" onClick={() => answer(false)}>Decline</button>
              <button className="btn primary" onClick={() => answer(true)}>Accept</button>
            </div>
          </>
        )}
      </div>
    </div>
  );
}
