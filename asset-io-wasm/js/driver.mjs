// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

/**
 * Drive asset-io operations with the host's native async I/O.
 *
 * Rust returns from every call before JavaScript awaits, so reads, writes and
 * yields are ordinary Promises on JavaScript's event loop. Each operation has at
 * most one read or write outstanding.
 */

const U64_MAX = (1n << 64n) - 1n;

function checkSize(size) {
  if (typeof size !== "bigint" || size < 0n || size > U64_MAX) {
    throw new RangeError("size must be a bigint in the u64 range");
  }
}

function checkFormat(format) {
  if (format !== undefined && typeof format !== "string") {
    throw new TypeError("format must be a string or undefined");
  }
}

/** Let other tasks run: a macrotask, not just a microtask. */
const yieldToEventLoop = () => new Promise((resolve) => setTimeout(resolve, 0));

/**
 * Run `op` to completion.
 *
 * - `readAt(offset: bigint, maxLen: number)` resolves to a Uint8Array of at
 *   least `minLen` bytes (reading the whole window is simplest) unless the
 *   source ends.
 * - `writeAt(offset: bigint, data: Uint8Array, { segment, role })` writes
 *   `data` at `offset`; `data` is a copy the callee may keep.
 *
 * Failures in either reject with the original error. An AbortSignal is checked
 * between steps and after host I/O settles; it does not interrupt I/O already
 * in flight. The caller frees `op`.
 */
export async function run(op, { readAt, writeAt, signal } = {}) {
  for (;;) {
    signal?.throwIfAborted();
    const event = op.step();
    if (event === "done") return;
    if (event === "yield") {
      await yieldToEventLoop();
    } else if (event === "read") {
      if (typeof readAt !== "function") throw new TypeError("readAt must be a function");
      const request = op.readRequest();
      const { offset, min_len: minLen, max_len: maxLen } = request;
      request.free();
      if (minLen > maxLen) throw new Error("invalid Wasm read descriptor");
      let bytes;
      try {
        // Rust has returned; nothing in Wasm is active during this await.
        bytes = await readAt(offset, maxLen);
        signal?.throwIfAborted();
        if (!(bytes instanceof Uint8Array)) {
          throw new TypeError("readAt must resolve to a Uint8Array");
        }
        if (bytes.length > maxLen) {
          throw new RangeError("readAt returned more than the requested window");
        }
      } catch (error) {
        op.fail(String(error));
        throw error;
      }
      op.supply(bytes);
    } else if (event === "write") {
      if (typeof writeAt !== "function") throw new TypeError("writeAt must be a function");
      const offset = op.writeOffset();
      const data = op.writeData();
      const tags = { segment: op.writeSegment(), role: op.writeRole() };
      try {
        await writeAt(offset, data, tags);
        signal?.throwIfAborted();
      } catch (error) {
        op.fail(String(error));
        throw error;
      }
    } else {
      throw new Error(`unknown operation event: ${event}`);
    }
  }
}

/** Run `op`, take its result with `take`, and always free it. */
async function using(op, io, take) {
  try {
    await run(op, io);
    return take?.(op);
  } finally {
    op.free();
  }
}

/** Parse a source; resolves to a `Structure` the caller frees. */
export async function parseAsync(wasm, size, readAt, { format, signal } = {}) {
  checkSize(size);
  checkFormat(format);
  if (typeof readAt !== "function") throw new TypeError("readAt must be a function");
  signal?.throwIfAborted();
  return using(wasm.Operation.parse(size, format), { readAt, signal }, (op) => op.takeStructure());
}

/** Read the C2PA manifest store; resolves to a Uint8Array, or undefined. */
export function readC2paAsync(wasm, structure, readAt, { signal } = {}) {
  return using(wasm.Operation.c2paStore(structure), { readAt, signal }, (op) => op.takeBytes());
}

/**
 * Write the asset with `updates` applied, in order from offset 0. Resolves to
 * the output's `Structure`, which the caller frees.
 */
export function writeAsync(wasm, structure, updates, readAt, writeAt, { signal } = {}) {
  return using(wasm.Operation.write(structure, updates), { readAt, writeAt, signal },
    (op) => op.takeStructure());
}

/**
 * Fill the C2PA placeholder of the asset `structure` describes, in place.
 * `readAt` and `writeAt` address the same asset. All reads come before the
 * first write, and a store that does not fit fails before any write.
 */
export function patchC2paAsync(wasm, structure, store, readAt, writeAt, { signal } = {}) {
  return using(wasm.Operation.patchC2pa(structure, store), { readAt, writeAt, signal });
}

/** Parse a browser Blob or File with `Blob.slice().arrayBuffer()`. */
export function parseBlob(wasm, blob, options) {
  return parseAsync(wasm, BigInt(blob.size), async (offset, maxLen) => {
    if (offset > BigInt(Number.MAX_SAFE_INTEGER)) {
      throw new RangeError("Blob offset exceeds JavaScript's safe integer range");
    }
    const start = Number(offset);
    const end = start + maxLen;
    if (!Number.isSafeInteger(end)) {
      throw new RangeError("Blob range exceeds JavaScript's safe integer range");
    }
    return new Uint8Array(await blob.slice(start, end).arrayBuffer());
  }, options);
}

/** The geometry summary of a `Structure`, freeing it. */
export function summarize(structure) {
  try {
    return JSON.parse(structure.summaryJson());
  } finally {
    structure.free();
  }
}
