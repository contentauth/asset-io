// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

/** Async positioned file I/O with Node's filesystem, not WASI or Rust I/O. */

function position(offset, len) {
  // Node's positioned read and write APIs take Number offsets.
  if (offset < 0n || offset + BigInt(len) > BigInt(Number.MAX_SAFE_INTEGER)) {
    throw new RangeError("file range exceeds JavaScript's safe integer range");
  }
  return Number(offset);
}

/** Read up to `maxLen` bytes at `offset`, retrying short reads until EOF. */
export async function readWindow(file, offset, maxLen) {
  const at = position(offset, maxLen);
  const bytes = new Uint8Array(maxLen);
  let len = 0;
  while (len < maxLen) {
    const { bytesRead } = await file.read(bytes, len, maxLen - len, at + len);
    if (bytesRead === 0) break;
    len += bytesRead;
  }
  return bytes.subarray(0, len);
}

/** Write all of `data` at `offset`. */
export async function writeWindow(file, offset, data) {
  const at = position(offset, data.length);
  let done = 0;
  while (done < data.length) {
    const { bytesWritten } = await file.write(data, done, data.length - done, at + done);
    done += bytesWritten;
  }
}

/** `readAt` and `writeAt` for an open FileHandle. */
export function fileIo(file) {
  return {
    readAt: (offset, maxLen) => readWindow(file, offset, maxLen),
    writeAt: (offset, data) => writeWindow(file, offset, data),
  };
}
