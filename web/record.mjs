/**
 * Writes src/recorded.json, the saved run that the page falls back on.
 * `npm run record` builds the page, then runs this.
 */
import { writeFile } from "node:fs/promises";
import { record } from "./test/engine.mjs";

const file = new URL("src/recorded.json", import.meta.url);
await writeFile(file, `${JSON.stringify(await record())}\n`);
