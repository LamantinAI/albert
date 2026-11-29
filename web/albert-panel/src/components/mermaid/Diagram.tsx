import { useEffect, useState } from "react";
import type { ReactNode } from "react";

import { copyText } from "../clipboard";
import { Button } from "../ui";
import { renderDiagram } from "./render";
import "./diagram.css";

export function Diagram({
  source,
  fallback,
}: {
  source: string;
  fallback: ReactNode;
}) {
  const [image, setImage] = useState<string | null>(null);
  const [copyStatus, setCopyStatus] = useState("");
  useEffect(() => {
    let active = true;
    void renderDiagram(source).then(
      (value) => {
        if (active) setImage(value);
      },
      () => {
        if (active) setImage(null);
      },
    );
    return () => {
      active = false;
    };
  }, [source]);
  if (!image) return fallback;
  return (
    <figure className="markdown-diagram">
      <img alt="Mermaid diagram" src={image} onError={() => setImage(null)} />
      <details>
        <summary>Diagram source</summary>
        {fallback}
        <Button
          type="button"
          variant="ghost"
          onClick={async () => {
            try {
              await copyText(source);
              setCopyStatus("Copied");
            } catch {
              setCopyStatus(
                "Could not copy. Select the source to copy it manually.",
              );
            }
          }}
        >
          Copy source
        </Button>
        {copyStatus && <small role="status">{copyStatus}</small>}
      </details>
    </figure>
  );
}
