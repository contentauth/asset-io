// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

import { open } from "node:fs/promises";
import wasm from "../pkg/asset_io_wasm.js";
import { parseAsync, summarize } from "./driver.mjs";
import { readWindow } from "./node-source.mjs";

const [path, format] = process.argv.slice(2);
if (!path) throw new Error("usage: node asset-io-wasm/js/inspect.mjs FILE [FORMAT]");
const file = await open(path, "r");
try {
  const { size } = await file.stat({ bigint: true });
  let reads = 0;
  const structure = await parseAsync(wasm, size, async (offset, len) => {
    reads++;
    return readWindow(file, offset, len);
  }, { format });
  console.error(`${reads} JavaScript async read completions`);
  console.log(JSON.stringify(summarize(structure), null, 2));
} finally {
  await file.close();
}
