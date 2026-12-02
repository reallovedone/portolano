/// <reference types="node" />
// Guards the rule "controls and shared pieces live in lib/ui": outside lib/ui and dev, a component
// must not write a raw <button>, <input>, <select> or <textarea>, nor restyle `.hint`, `.note`,
// `.muted` or `.link` by hand. Use Button, IconButton, TextField, Select, Hint… instead. A
// justified exception goes in the lists below, with the reason, and nowhere else.

import { readFileSync, readdirSync, statSync } from "node:fs";
import { join, relative } from "node:path";

import { describe, expect, it } from "vitest";

// Tests run from the ui folder (pnpm --dir ui test).
const ROOT = join(process.cwd(), "src");

function walk(dir: string, out: string[] = []): string[] {
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) walk(full, out);
    else out.push(full);
  }
  return out;
}

const FILES = walk(ROOT)
  .filter((f) => f.endsWith(".svelte"))
  .map((f) => relative(ROOT, f))
  .filter((f) => !f.startsWith("lib/ui/") && !f.startsWith("dev/"));

/** Raw controls that really are not a Button/Field: file -> tags allowed, and why. */
const RAW_CONTROL_EXCEPTIONS: Record<string, { tags: string[]; why: string }> = {
  "lib/tabs/TabBar.svelte": { tags: ["button"], why: "role=tab with a roving tabindex" },
  "lib/tabs/SessionToolbar.svelte": { tags: ["button"], why: "the toolbar's show/hide handle, a custom pill" },
  "lib/tree/ConnectionTree.svelte": {
    tags: ["button"],
    why: "tree twisty (not focusable, aria-hidden) and the inline share-status badge button",
  },
};

/** Hand-written secondary-text rules kept on purpose: file -> selectors allowed, and why. */
const RULE_EXCEPTIONS: Record<string, { selectors: string[]; why: string }> = {
  "lib/sessions/FramebufferView.svelte": { selectors: [".hint"], why: "overlay text, styled by the view" },
  "lib/sessions/TerminalView.svelte": { selectors: [".hint"], why: "overlay text, styled by the view" },
  "lib/sessions/term/KnownHosts.svelte": { selectors: [".muted"], why: "table cell text, not a field hint" },
};

const SOURCE = new Map(FILES.map((f) => [f, readFileSync(join(ROOT, f), "utf8")]));

/** Markup of a component: without comments, <script> and <style>. */
function markup(file: string): string {
  return (SOURCE.get(file) ?? "")
    .replace(/<!--[\s\S]*?-->/g, "")
    .replace(/<script[^>]*>[\s\S]*?<\/script>/g, "")
    .replace(/<style[^>]*>[\s\S]*?<\/style>/g, "");
}

/** Style text of a component, without comments. */
function styles(file: string): string {
  return [...(SOURCE.get(file) ?? "").matchAll(/<style[^>]*>([\s\S]*?)<\/style>/g)]
    .map((m) => m[1] ?? "")
    .join("\n")
    .replace(/\/\*[\s\S]*?\*\//g, "");
}

describe("lib/ui primitives", () => {
  it("scans the components outside lib/ui and dev", () => {
    expect(FILES.length).toBeGreaterThan(50);
  });

  it("has no raw <button>, <input>, <select> or <textarea> outside the listed exceptions", () => {
    const found: string[] = [];
    for (const file of FILES) {
      const allowed = RAW_CONTROL_EXCEPTIONS[file]?.tags ?? [];
      for (const tag of ["button", "input", "select", "textarea"]) {
        if (!allowed.includes(tag) && new RegExp(`<${tag}[\\s>]`).test(markup(file))) found.push(`${file}: <${tag}>`);
      }
    }
    expect(found).toEqual([]);
  });

  it("has no hand-written .hint, .note, .muted or .link rule outside the listed exceptions", () => {
    const found: string[] = [];
    for (const file of FILES) {
      const allowed = RULE_EXCEPTIONS[file]?.selectors ?? [];
      for (const match of styles(file).matchAll(/(^|[},])\s*(\.(?:hint|note|muted|link))\b[^{]*\{/g)) {
        const selector = match[2] ?? "";
        if (!allowed.includes(selector)) found.push(`${file}: ${selector}`);
      }
    }
    expect(found).toEqual([]);
  });

  it("lists only exceptions that still exist", () => {
    // A stale entry would silently allow the pattern to come back.
    const stale: string[] = [];
    for (const [file, { tags }] of Object.entries(RAW_CONTROL_EXCEPTIONS)) {
      for (const tag of tags) if (!new RegExp(`<${tag}[\\s>]`).test(markup(file))) stale.push(`${file}: <${tag}>`);
    }
    for (const [file, { selectors }] of Object.entries(RULE_EXCEPTIONS)) {
      for (const selector of selectors) {
        if (!new RegExp(`(^|[},])\\s*\\${selector}\\b[^{]*\\{`).test(styles(file))) stale.push(`${file}: ${selector}`);
      }
    }
    expect(stale).toEqual([]);
  });
});
