import { uiPath } from "../../api/paths";

const RENDER_TIMEOUT = 8_000;
let frameReady: Promise<Window> | undefined;

function loadFrame(): Promise<Window> {
  if (frameReady) return frameReady;
  frameReady = new Promise<Window>((resolve, reject) => {
    const frame = document.createElement("iframe");
    frame.className = "mermaid-renderer-frame";
    frame.title = "Diagram renderer";
    frame.setAttribute("aria-hidden", "true");
    frame.tabIndex = -1;
    frame.sandbox.add("allow-scripts");
    frame.referrerPolicy = "no-referrer";
    const failed = () => {
      frame.remove();
      frameReady = undefined;
      reject(new Error("Diagram renderer unavailable"));
    };
    const timeout = window.setTimeout(failed, RENDER_TIMEOUT);
    frame.addEventListener(
      "load",
      () => {
        window.clearTimeout(timeout);
        if (frame.contentWindow) resolve(frame.contentWindow);
        else failed();
      },
      { once: true },
    );
    frame.addEventListener(
      "error",
      () => {
        window.clearTimeout(timeout);
        failed();
      },
      { once: true },
    );
    frame.src = uiPath("/mermaid-frame.html");
    document.body.append(frame);
  });
  return frameReady;
}

export async function renderDiagram(source: string): Promise<string | null> {
  if (source.length > 16_384) return null;
  const frame = await loadFrame();
  return new Promise((resolve) => {
    const channel = new MessageChannel();
    const timeout = window.setTimeout(() => {
      channel.port1.close();
      resolve(null);
    }, RENDER_TIMEOUT);
    channel.port1.onmessage = (event: MessageEvent<unknown>) => {
      window.clearTimeout(timeout);
      channel.port1.close();
      const svg = event.data;
      resolve(
        typeof svg === "string" &&
          svg.startsWith("<svg") &&
          svg.length <= 1_000_000
          ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}`
          : null,
      );
    };
    // The frame has an opaque origin. The private port receives its response.
    frame.postMessage(source, "*", [channel.port2]);
  });
}
