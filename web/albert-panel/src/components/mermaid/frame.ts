import mermaid from "mermaid";

mermaid.initialize({
  startOnLoad: false,
  securityLevel: "strict",
  htmlLabels: false,
  theme: "base",
  themeVariables: {
    darkMode: true,
    background: "#151515",
    primaryColor: "#282828",
    primaryTextColor: "#eee9dc",
    primaryBorderColor: "#caa24a",
    lineColor: "#aaa897",
    textColor: "#eee9dc",
  },
  maxTextSize: 16_384,
  maxEdges: 180,
  suppressErrorRendering: true,
});

let sequence = 0;
window.addEventListener("message", async (event: MessageEvent<unknown>) => {
  const port = event.ports[0];
  const source = event.data;
  if (window.parent === window || event.source !== window.parent || !port)
    return;
  try {
    if (
      typeof source !== "string" ||
      source.length > 16_384 ||
      /^\s*---(?:\r?\n|$)/.test(source) ||
      /%%\s*\{/.test(source)
    ) {
      port.postMessage(null);
      return;
    }
    const { svg } = await mermaid.render(
      `albert-diagram-${++sequence}`,
      source,
    );
    port.postMessage(svg.startsWith("<svg") ? svg : null);
  } catch {
    port.postMessage(null);
  } finally {
    port.close();
  }
});
