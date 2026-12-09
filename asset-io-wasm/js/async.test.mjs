// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFile, mkdtemp, open, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { setImmediate as nextTurn } from "node:timers/promises";
import test from "node:test";

import wasm from "../pkg/asset_io_wasm.js";
import {
  parseAsync,
  parseBlob,
  patchC2paAsync,
  readC2paAsync,
  run,
  summarize,
  writeAsync,
} from "./driver.mjs";
import { fileIo, readWindow } from "./node-source.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const oracle = fileURLToPath(new URL("../target/debug/examples/inspect", import.meta.url));
const native = (...args) => execFileSync(oracle, args);
const jpeg = Uint8Array.of(0xff, 0xd8, 0xff, 0xd9);
const fixtures = [["Designer.jpeg", undefined], ["GreenCat.png", "png"]];
const XMP = new TextEncoder().encode('<x:xmpmeta xmlns:x="adobe:ns:meta/"/>');

async function withTempDir(f) {
  const dir = await mkdtemp(join(tmpdir(), "asset-io-wasm-"));
  try {
    return await f(dir);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
}

/** Parse a file with Wasm, reading through Node's async filesystem. */
async function parseFile(path, format) {
  const file = await open(path, "r");
  try {
    const { size } = await file.stat({ bigint: true });
    return await parseAsync(wasm, size, fileIo(file).readAt, { format });
  } finally {
    await file.close();
  }
}

for (const [name, format] of fixtures) {
  test(`native JS async file reads match blocking Rust: ${name}`, async () => {
    const path = `${root}tests/fixtures/${name}`;
    const expected = JSON.parse(native(path, ...(format ? [format] : [])).toString());
    const file = await open(path, "r");
    try {
      const { size } = await file.stat({ bigint: true });
      let reads = 0;
      let eventLoopTurns = 0;
      let active = false;
      const structure = await parseAsync(wasm, size, async (offset, maxLen) => {
        assert.equal(active, false, "one outstanding read per operation");
        active = true;
        assert.equal(typeof offset, "bigint");
        assert.ok(offset >= 0n && offset + BigInt(maxLen) <= size);
        reads++;
        // A macrotask must run while the operation is suspended, not just a
        // Promise.resolve microtask masquerading as async I/O.
        await nextTurn();
        eventLoopTurns++;
        const bytes = await readWindow(file, offset, maxLen);
        active = false;
        return bytes;
      }, { format });
      assert.ok(reads > 1, "exercise multiple Wasm suspensions");
      assert.equal(eventLoopTurns, reads);
      assert.deepEqual(summarize(structure), expected);
    } finally {
      await file.close();
    }
  });

  test(`async write, read-back and in-place patch match blocking Rust: ${name}`, () =>
    withTempDir(async (dir) => {
      const input = `${root}tests/fixtures/${name}`;
      const fmt = format ? [format] : [];
      const placeholder = new Uint8Array(native("--store", "0"));
      const signed = new Uint8Array(native("--store", "7"));
      assert.equal(placeholder.length, signed.length);

      // Native: the ordinary blocking API.
      const [xmpFile, storeFile, signedFile] = ["xmp", "store", "signed"].map((f) => join(dir, f));
      await writeFile(xmpFile, XMP);
      await writeFile(storeFile, placeholder);
      await writeFile(signedFile, signed);
      const nativeOut = join(dir, "native");
      native("--write", input, nativeOut, xmpFile, storeFile, ...fmt);
      const nativePatched = join(dir, "native-patched");
      await copyFile(nativeOut, nativePatched);
      native("--patch", nativePatched, signedFile, ...fmt);

      // Wasm: every byte read and written by Node's async filesystem.
      const source = await parseFile(input, format);
      const updates = new wasm.Updates();
      updates.setXmp(XMP);
      updates.setC2pa(placeholder);
      const outPath = join(dir, "wasm");
      const src = await open(input, "r");
      const out = await open(outPath, "w+");
      let written;
      try {
        let next = 0n;
        let writes = 0;
        written = await writeAsync(wasm, source, updates, fileIo(src).readAt,
          async (offset, data, { segment, role }) => {
            assert.equal(offset, next, "output is written in order");
            assert.equal(typeof segment, "number");
            assert.ok(["header", "payload", "trailer"].includes(role));
            next += BigInt(data.length);
            writes++;
            await nextTurn();
            await fileIo(out).writeAt(offset, data);
          });
        assert.ok(writes > 1);
        assert.equal(written.size, next);
      } finally {
        source.free();
        updates.free();
        await src.close();
        await out.close();
      }
      assert.deepEqual(await readFile(outPath), await readFile(nativeOut));

      // Read the store back, then fill the placeholder in place, reusing the
      // structure the write returned instead of parsing the output again.
      const file = await open(outPath, "r+");
      try {
        const io = fileIo(file);
        assert.deepEqual(await readC2paAsync(wasm, written, io.readAt), placeholder);
        let wrote = false;
        let patchWrites = 0;
        await patchC2paAsync(wasm, written, signed,
          async (offset, maxLen) => {
            assert.equal(wrote, false, "a patch reads everything before writing");
            return io.readAt(offset, maxLen);
          },
          async (offset, data, { role }) => {
            wrote = true;
            patchWrites++;
            assert.ok(["header", "payload", "trailer"].includes(role));
            await io.writeAt(offset, data);
          });
        assert.ok(patchWrites >= 1);
        assert.deepEqual(await readC2paAsync(wasm, written, io.readAt), signed);
      } finally {
        written.free();
        await file.close();
      }
      assert.deepEqual(await readFile(outPath), await readFile(nativePatched));
      assert.deepEqual(summarize(await parseFile(outPath, format)),
        JSON.parse(native(nativePatched, ...fmt).toString()));
    }));
}

test("a store that does not fit fails before any write", async () => {
  const data = await readFile(`${root}tests/fixtures/GreenCat.png`);
  const placeholder = new Uint8Array(native("--store", "0"));
  const readAt = async (offset, len) => data.subarray(Number(offset), Number(offset) + len);
  const source = await parseAsync(wasm, BigInt(data.length), readAt, { format: "png" });
  const updates = new wasm.Updates();
  updates.setC2pa(placeholder);
  const chunks = [];
  const written = await writeAsync(wasm, source, updates, readAt,
    async (_, bytes) => { chunks.push(bytes); });
  source.free();
  updates.free();
  const output = Buffer.concat(chunks);
  const outRead = async (offset, len) => output.subarray(Number(offset), Number(offset) + len);
  try {
    await assert.rejects(
      patchC2paAsync(wasm, written, placeholder.subarray(1), outRead,
        () => assert.fail("must not write")),
      /placeholder/,
    );
  } finally {
    written.free();
  }
});

test("updates shared by an operation cannot change until it is freed", async () => {
  const source = await parseAsync(wasm, 4n,
    async (offset, len) => jpeg.slice(Number(offset), Number(offset) + len));
  const updates = new wasm.Updates();
  const op = wasm.Operation.write(source, updates);
  assert.throws(() => updates.removeXmp(), /in use/);
  op.free();
  updates.removeXmp();
  updates.free();
  source.free();
});

test("ZIP parsing yields to the event loop between batches", async () => {
  const data = await readFile(`${root}tests/fixtures/zip_reference.zip`);
  const op = wasm.Operation.parse(BigInt(data.length));
  const events = new Map();
  const step = op.step.bind(op);
  op.step = () => {
    const event = step();
    events.set(event, (events.get(event) ?? 0) + 1);
    return event;
  };
  try {
    await run(op, {
      readAt: async (offset, len) => data.subarray(Number(offset), Number(offset) + len),
    });
    assert.equal(summarize(op.takeStructure()).container, "zip");
  } finally {
    op.free();
  }
  assert.ok(events.get("yield") > 0, `expected yields, saw ${[...events]}`);
});

test("Blob adapter uses async arrayBuffer and matches the file adapter", async () => {
  const data = await readFile(`${root}tests/fixtures/GreenCat.png`);
  const expected = summarize(await parseAsync(wasm, BigInt(data.length), async (offset, len) => {
    await nextTurn();
    return data.subarray(Number(offset), Number(offset) + len);
  }));
  assert.deepEqual(summarize(await parseBlob(wasm, new Blob([data]))), expected);
});

test("separate operations interleave on JavaScript's event loop", async () => {
  const seen = [];
  async function drive(id) {
    return summarize(await parseAsync(wasm, 4n, async (offset, len) => {
      seen.push(id);
      await nextTurn();
      return jpeg.slice(Number(offset), Number(offset) + len);
    }));
  }
  const [a, b] = await Promise.all([drive("a"), drive("b")]);
  assert.deepEqual(a, b);
  assert.deepEqual(seen.slice(0, 2), ["a", "b"]);
  assert.ok(seen.length >= 4, "detection and parsing each suspend");
});

test("pending reads are stable, supplied bytes are owned, and misuse throws", () => {
  const op = wasm.Operation.parse(4n);
  try {
    assert.equal(op.readRequest(), undefined);
    assert.throws(() => op.supply(jpeg), /no read is pending/);
    assert.throws(() => op.takeStructure(), /not finished/);
    assert.throws(() => op.writeData(), /no write is pending/);
    assert.equal(op.step(), "read");
    assert.throws(() => op.step(), /pending read/);
    let req = op.readRequest();
    const descriptor = [req.offset, req.min_len, req.max_len];
    req.free();
    req = op.readRequest();
    assert.deepEqual([req.offset, req.min_len, req.max_len], descriptor);
    req.free();
    assert.throws(() => op.supply(new Uint8Array(descriptor[2] + 1)), /more bytes/);
    for (let event = "read"; event !== "done"; event = op.step()) {
      req = op.readRequest();
      const response = jpeg.slice(Number(req.offset), Number(req.offset) + req.max_len);
      req.free();
      op.supply(response);
      response.fill(0);
    }
    assert.equal(summarize(op.takeStructure()).container, "jpeg");
    assert.throws(() => op.takeStructure(), /no result/);
    assert.equal(op.step(), "done");
  } finally {
    op.free();
  }
});

test("host failures are terminal and preserve their message", () => {
  const op = wasm.Operation.parse(4n);
  try {
    assert.equal(op.step(), "read");
    op.fail("native JS read rejected");
    assert.throws(() => op.step(), /native JS read rejected/);
    assert.throws(() => op.step(), /native JS read rejected/);
    assert.throws(() => op.takeStructure(), /native JS read rejected/);
  } finally {
    op.free();
  }
});

test("read rejection, EOF, malformed data, and oversized/wrong responses reject", async () => {
  const failure = new Error("filesystem failure");
  await assert.rejects(parseAsync(wasm, 4n, async () => { throw failure; }),
    (error) => error === failure);
  await assert.rejects(parseAsync(wasm, 4n, async () => new Uint8Array()),
    /failed to fill whole buffer|end of/);
  await assert.rejects(parseAsync(wasm, 4n, async () => Uint8Array.of(1, 2, 3, 4)));
  await assert.rejects(parseAsync(wasm, 4n, async () => new Uint8Array(5)), /more than/);
  await assert.rejects(parseAsync(wasm, 4n, async () => [1, 2, 3, 4]), /Uint8Array/);
  // Content detection wins over the format, so an unknown format fails only
  // for content nothing detects.
  await assert.rejects(
    parseAsync(wasm, 4n, async () => Uint8Array.of(1, 2, 3, 4), { format: "unsupported" }),
    /Unsupported format/,
  );
  assert.equal(summarize(await parseAsync(wasm, 4n, async () => jpeg,
    { format: "unsupported" })).container, "jpeg");
});

test("invalid sizes are rejected before invoking Wasm or I/O", async () => {
  for (const size of [-1n, 1n << 64n, 4, NaN]) {
    await assert.rejects(parseAsync(wasm, size, () => {
      assert.fail("invalid size must not read");
    }), /size must be a bigint/);
  }
  await assert.rejects(parseAsync(wasm, 4n, undefined), /readAt must be/);
  await assert.rejects(parseAsync(wasm, 4n, async () => jpeg, { format: 42 }),
    /format must be/);
  await assert.rejects(readWindow(null, BigInt(Number.MAX_SAFE_INTEGER), 2), /safe integer/);
});

test("AbortSignal cancels before starting and after host I/O settles", async () => {
  const alreadyAborted = new AbortController();
  alreadyAborted.abort();
  await assert.rejects(parseAsync(wasm, 4n, () => {
    assert.fail("already aborted operation must not read");
  }, { signal: alreadyAborted.signal }), { name: "AbortError" });

  const free = wasm.Operation.prototype.free;
  let freed = 0;
  wasm.Operation.prototype.free = function () {
    freed++;
    free.call(this);
  };
  try {
    const controller = new AbortController();
    let settled = false;
    await assert.rejects(parseAsync(wasm, 4n, async () => {
      controller.abort();
      await nextTurn();
      assert.equal(freed, 0, "wait for host completion before freeing");
      settled = true;
      return jpeg;
    }, { signal: controller.signal }), { name: "AbortError" });
    assert.equal(settled, true);
    assert.equal(freed, 1);
  } finally {
    wasm.Operation.prototype.free = free;
  }
});

test("module uses no WASI filesystem or Rust async runtime", async () => {
  const bytes = await readFile(new URL("../pkg/asset_io_wasm_bg.wasm", import.meta.url));
  const module = await WebAssembly.compile(bytes);
  const imports = WebAssembly.Module.imports(module);
  assert.equal(imports.some(({ module }) => module.startsWith("wasi")), false);
});
