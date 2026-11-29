import type { ExtraProps } from "react-markdown";

export function diagramSource(
  node: ExtraProps["node"],
  markdown: string,
): string | null {
  const code = node?.children[0];
  if (
    code?.type !== "element" ||
    code.tagName !== "code" ||
    !Array.isArray(code.properties.className) ||
    !code.properties.className.includes("language-mermaid")
  )
    return null;

  const start = code.position?.start.offset;
  const end = code.position?.end.offset;
  if (start === undefined || end === undefined) return null;
  const lines = markdown.slice(start, end).trimEnd().split("\n");
  const fence = lines[0]?.match(/^\s*(`{3,}|~{3,})/)?.[1];
  if (!fence || lines.length < 2) return null;
  const closing =
    lines
      .at(-1)
      ?.replace(/^(?:[ \t]*>[ \t]?)+/, "")
      .trim() ?? "";
  if (
    closing.length < fence.length ||
    ![...closing].every((char) => char === fence[0])
  ) {
    return null;
  }
  return code.children
    .map((child) => (child.type === "text" ? child.value : ""))
    .join("")
    .replace(/\n$/, "");
}
