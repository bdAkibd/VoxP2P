export type MarkdownSegment =
  | { t: "text"; v: string }
  | { t: "br" }
  | { t: "code"; v: string }
  | { t: "pre"; v: string }
  | { t: "b"; v: string }
  | { t: "i"; v: string }
  | { t: "a"; v: string; href: string };

const FENCE_RE = /```([\s\S]*?)```/g;
const INLINE_RE = /`([^`\n]+)`|\*\*([^*\n]+)\*\*|\*([^*\n]+)\*|(https?:\/\/[^\s<>"'`]+)/g;

function safeHttpUrl(raw: string): string | null {
  try {
    const url = new URL(raw);
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    return url.href;
  } catch {
    return null;
  }
}

function pushText(out: MarkdownSegment[], value: string) {
  const lines = value.split("\n");
  lines.forEach((line, idx) => {
    if (idx > 0) out.push({ t: "br" });
    if (line.length > 0) out.push({ t: "text", v: line });
  });
}

function parseInline(text: string, out: MarkdownSegment[]) {
  let last = 0;
  INLINE_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = INLINE_RE.exec(text)) !== null) {
    if (m.index > last) pushText(out, text.slice(last, m.index));
    last = m.index + m[0].length;

    if (m[1] !== undefined) {
      out.push({ t: "code", v: m[1] });
    } else if (m[2] !== undefined) {
      out.push({ t: "b", v: m[2] });
    } else if (m[3] !== undefined) {
      out.push({ t: "i", v: m[3] });
    } else if (m[4] !== undefined) {
      const href = safeHttpUrl(m[4]);
      if (href) {
        out.push({ t: "a", v: m[4], href });
      } else {
        pushText(out, m[4]);
      }
    }
  }
  if (last < text.length) pushText(out, text.slice(last));
}

/**
 * Converts message text into a list of plain segments. The result is rendered
 * with Svelte text interpolation, so no HTML is ever injected from message content.
 */
export function parseMarkdown(raw: string): MarkdownSegment[] {
  const out: MarkdownSegment[] = [];
  if (!raw) return out;

  let last = 0;
  FENCE_RE.lastIndex = 0;
  let m: RegExpExecArray | null;
  while ((m = FENCE_RE.exec(raw)) !== null) {
    if (m.index > last) parseInline(raw.slice(last, m.index), out);
    out.push({ t: "pre", v: m[1] });
    last = m.index + m[0].length;
  }
  if (last < raw.length) parseInline(raw.slice(last), out);
  return out;
}
