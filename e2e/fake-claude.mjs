// Stands in for the claude CLI so the E2E run makes no model calls. It appends its
// arguments to fake-claude.log next to itself, then fails. T3 runs .mjs binaries through
// node, so this works on every OS.
import fs from "node:fs";
import path from "node:path";

const args = process.argv.slice(2);
if (args.includes("--version")) {
  console.log("2.1.300 (Claude Code)");
  process.exit(0);
}
fs.appendFileSync(path.join(import.meta.dirname, "fake-claude.log"), JSON.stringify(args) + "\n");
console.error("Error: fake claude does not run turns.");
process.exit(1);
