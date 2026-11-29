import { expect, test } from "@playwright/test";

import { message, readyFixture, session } from "./fixture";

function mermaid(source: string, close = true) {
  return ["```mermaid", source, ...(close ? ["```"] : [])].join("\n");
}

test("closed Mermaid blocks render as inert images and preserve their source", async ({
  page,
}) => {
  await readyFixture(page);
  const externalRequests: string[] = [];
  await page.route("https://fixtures.example/**", (route) => {
    externalRequests.push(route.request().url());
    return route.abort();
  });
  const flow = "flowchart LR\n  A[Start] --> B[Finish]";
  const sequence = "sequenceDiagram\n  Alice->>Bob: Hello";
  const incomplete = "flowchart TD\n  C[Still streaming] --> D[Later]";
  const invalid = "not a Mermaid diagram";
  const externalImage =
    'flowchart LR\n  A@{ img: "https://fixtures.example/pixel.png", label: "Resource" } --> B';
  const externalLink = flow + '\n  click A "https://fixtures.example/target"';
  await page.route("**/api/v1/sessions/*/messages?*", (route) =>
    route.fulfill({
      json: {
        items: [
          {
            ...message(2),
            role: "assistant",
            content: [
              mermaid(flow),
              mermaid(sequence),
              mermaid(externalImage),
              mermaid(externalLink),
              mermaid(invalid),
              mermaid(incomplete, false),
            ].join("\n\n"),
          },
        ],
        has_more: false,
        next_cursor: null,
        through_id: "message-2",
      },
    }),
  );
  await page.goto("/ui/chats/session-1");
  const diagrams = page.getByRole("img", { name: "Mermaid diagram" });
  await expect(diagrams.nth(1)).toBeVisible();
  await expect
    .poll(() =>
      diagrams.first().evaluate((img: HTMLImageElement) => img.naturalWidth),
    )
    .toBeGreaterThan(0);
  await expect(page.locator(".mermaid-renderer-frame")).toHaveAttribute(
    "sandbox",
    "allow-scripts",
  );
  await expect(page.locator(".message-assistant svg a")).toHaveCount(0);
  await diagrams.first().locator("..").getByText("Diagram source").click();
  await expect(page.locator(".markdown-diagram pre").first()).toContainText(
    "A[Start] --> B[Finish]",
  );
  await page.evaluate(() => {
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: {
        writeText: (text: string) => {
          window.sessionStorage.setItem("copied-diagram", text);
        },
      },
    });
  });
  await page.getByRole("button", { name: "Copy source" }).click();
  expect(
    await page.evaluate(() => window.sessionStorage.getItem("copied-diagram")),
  ).toBe(flow);
  await expect(page.locator("pre").filter({ hasText: invalid })).toBeVisible();
  await expect(
    page.locator("pre").filter({ hasText: "Still streaming" }),
  ).toBeVisible();
  expect(externalRequests).toEqual([]);
});

test("an active response renders a diagram only after the closing fence", async ({
  page,
}) => {
  await readyFixture(page);
  const source = "flowchart LR\n  A --> B";
  let text = mermaid(source, false);
  await page.route("**/api/v1/sessions/*/state", (route) =>
    route.fulfill({
      json: {
        session,
        active_attempt: {
          id: "diagram-attempt",
          session_id: session.id,
          state: "running",
        },
        runtime_epoch: "epoch-1",
        status: [],
        progress: null,
        text: {
          attempt_id: "diagram-attempt",
          generation: "one",
          text,
          offset: text.length,
          state: "streaming",
          message_ids: [],
          truncated: false,
        },
      },
    }),
  );
  await page.goto("/ui/chats/session-1");
  await expect(
    page.locator("pre").filter({ hasText: "flowchart LR" }),
  ).toBeVisible();
  await expect(page.locator(".mermaid-renderer-frame")).toHaveCount(0);
  text = mermaid(source);
  await page.reload();
  await expect(
    page.getByRole("img", { name: "Mermaid diagram" }),
  ).toBeVisible();
});
