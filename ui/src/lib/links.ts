/** Splits text into plain runs and http(s) URLs (same rules as core/src/chat/links.rs). */
export function splitLinks(text: string): { link: boolean; text: string }[] {
  const out: { link: boolean; text: string }[] = [];
  let rest = text;
  for (;;) {
    const i = [rest.indexOf("https://"), rest.indexOf("http://")].filter((x) => x >= 0);
    if (i.length === 0) break;
    const start = Math.min(...i);
    if (start > 0) out.push({ link: false, text: rest.slice(0, start) });
    const tail = rest.slice(start);
    let end = tail.search(/[\s<>"]/);
    if (end < 0) end = tail.length;
    // Trailing punctuation is almost never part of the URL.
    while (end > 0 && ".,)!?;:'".includes(tail[end - 1])) end--;
    const scheme = tail.startsWith("https://") ? 8 : 7;
    if (end <= scheme) {
      out.push({ link: false, text: tail.slice(0, scheme) });
      rest = tail.slice(scheme);
      continue;
    }
    out.push({ link: true, text: tail.slice(0, end) });
    rest = tail.slice(end);
  }
  if (rest) out.push({ link: false, text: rest });
  return out;
}
