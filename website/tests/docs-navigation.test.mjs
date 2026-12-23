import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { test } from "node:test";

const dist = new URL("../dist/", import.meta.url);
const base = process.env.GPUI_TEST_BASE ?? "/";

test("keeps HTML navigation under the Astro base", async () => {
  const routes = [
    [
      "",
      [
        "",
        "docs/",
        "docs/examples/",
        "community/",
        "docs/concepts/views-elements/#style-a-div",
        "docs/concepts/actions/",
        "docs/app/accessibility/",
      ],
    ],
    ["docs/", ["", "docs/", "docs/installation/", "community/"]],
    ["docs/examples/", ["examples/patterns/"]],
    ["community/", ["community/"]],
    ["examples/patterns/", ["docs/examples/"]],
  ];
  for (const [page, targets] of routes) {
    const html = await readFile(new URL(`${page}index.html`, dist), "utf8");
    for (const target of targets) {
      const href = `${base}${target}`;
      assert.ok(html.includes(`href="${href}"`), `${base}${page} → ${href}`);
      const [route, anchor] = target.split("#");
      const destination = await readFile(
        new URL(`${route}index.html`, dist),
        "utf8",
      );
      if (anchor) {
        assert.ok(destination.includes(`id="${anchor}"`), href);
      }
    }
  }

  const docs = await readFile(new URL("docs/index.html", dist), "utf8");
  assert.ok(docs.includes(`href="${base}docs/" aria-current="page"`));
  assert.ok(docs.includes('href="https://docs.rs/gpui"'));
  const patterns = await readFile(
    new URL("examples/patterns/index.html", dist),
    "utf8",
  );
  assert.ok(
    patterns.includes(`href="${base}docs/examples/" aria-current="location"`),
  );
});
