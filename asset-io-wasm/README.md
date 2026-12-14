# asset-io for Wasm / JavaScript (proof)

This standalone Cargo package proves that asset-io runs with the host
language's own async I/O. Rust computes; JavaScript does every read and write,
awaiting its own Promises between steps. It covers parsing, reading the C2PA
store and items, planning, writing and in-place C2PA patching.

**No Rust runtime, callbacks or WASI.** The module targets
`wasm32-unknown-unknown`. Every call into Wasm is synchronous and returns
before JavaScript awaits anything. Rust never calls back into JavaScript, and no
Tokio runtime or async bridge is involved. Independent operations interleave on
the event loop; each has at most one read or write outstanding.

The bindings are a thin wrapper over the core's `asset_io::operation::Operation`,
the same state machine the C bindings' `asset_io_op_*` functions use.

## Build and run (Node.js)

Requirements: Rust 1.88+, Node.js 18.16+ and wasm-pack 0.14.0. From the
repository root:

```sh
rustup target add wasm32-unknown-unknown
# Only if wasm-pack is not already installed:
cargo install wasm-pack --version 0.14.0 --locked

wasm-pack build asset-io-wasm --target nodejs --dev --no-opt -- \
  --locked --target-dir "$PWD/asset-io-wasm/target"
cargo build --locked --manifest-path asset-io-wasm/Cargo.toml \
  --example inspect --target-dir asset-io-wasm/target
node --test asset-io-wasm/js/async.test.mjs
node asset-io-wasm/js/inspect.mjs tests/fixtures/Designer.jpeg
```

Features forward to the core crate. The default is `jpeg`, `png` and `zip`;
ZIP is included so the tests exercise cooperative yields.

The tests drive the real Wasm module with `node:fs/promises` and compare it with
a native blocking Rust oracle (`examples/inspect.rs`), as follows:

- **Parsing:** the geometry summary matches the oracle's, with a macrotask
  awaited between reads to prove event-loop progress while Rust is suspended.
- **Writing:** JPEG and PNG written with XMP and a C2PA placeholder, through
  async positional reads and writes, are byte-identical to the native write.
- **Reading back:** the store read back from the written file is the
  placeholder.
- **Patching:** the placeholder, filled in place through the same file handle,
  gives bytes identical to the native patch, with all reads before the first
  write. A store of the wrong size fails before any write.
- **Robustness:** yields, interleaved operations, the Blob adapter, EOF, host
  failures, invalid responses, `AbortSignal`, shared updates and the absence of
  WASI imports.

## JavaScript API

`js/driver.mjs` runs operations with any async I/O:

```js
import wasm from "./asset-io-wasm/pkg/asset_io_wasm.js";
import { parseAsync, readC2paAsync, writeAsync, patchC2paAsync } from "./asset-io-wasm/js/driver.mjs";

const readAt = (offset, maxLen) => source.readAt(offset, maxLen);   // -> Uint8Array
const writeAt = (offset, data) => output.writeAt(offset, data);     // -> Promise

const structure = await parseAsync(wasm, sourceSize, readAt, { format: "jpg" });
const store = await readC2paAsync(wasm, structure, readAt);       // Uint8Array | undefined

const updates = new wasm.Updates();
updates.setC2pa(placeholder);
const written = await writeAsync(wasm, structure, updates, readAt, writeAt);

// Fill the placeholder in place, without parsing the output again.
await patchC2paAsync(wasm, written, signedStore, outputReadAt, outputWriteAt);
```

- Offsets are lossless `bigint`s; lengths are numbers. `readAt` resolves to at
  least the minimum bytes requested, unless the source ends. Reading the whole
  window is simplest. More than the window, or a non-`Uint8Array`, is an error.
- `writeAt(offset, data, { segment, role })` receives a copy it may keep, tagged
  with its segment and role ("header", "payload" or "trailer") for hashing as
  you write. Writes are sequential from 0; a patch's are at absolute offsets of
  the patched asset.
- `run(op, { readAt, writeAt, signal })` drives any `wasm.Operation`, and
  awaits a macrotask on `"yield"`. `AbortSignal` is checked between steps and
  after host I/O settles. It does not interrupt a read already in flight.
- `Structure`, `Updates` and `Operation` objects must be freed. The helpers free
  their operations; returned structures belong to the caller. `summarize(s)`
  returns a structure's summary and frees it.

The low-level `Operation` is synchronous: `step()` returns `"read"`, `"write"`,
`"yield"` or `"done"`, and the rest of the API services each event:

| Event or task | Methods |
|---|---|
| Read | `readRequest()`, `supply(bytes)` |
| Write | `writeOffset()`, `writeData()`, `writeSegment()`, `writeRole()` |
| Done | `takeStructure()`, `takeBytes()` |
| Host I/O failure | `fail(message)` |

Constructors are `Operation.parse`, `readItem`, `c2paStore`, `plan`, `write` and
`patchC2pa`. Errors throw and are final, except stepping with a read pending.

**Bytes cross the boundary by copy.** A view of Wasm memory would be invalidated
if memory grew while JavaScript awaited its I/O. Reads already arrive in fresh
`Uint8Array`s, so the copy in is cheap. Writes are copied out so `writeAt` can
keep them across its own awaits.

## Browser Blob/File adapter

```sh
wasm-pack build asset-io-wasm --target web --out-dir pkg-web --dev --no-opt -- \
  --locked --target-dir "$PWD/asset-io-wasm/target"
```

```js
import init, * as wasm from "./asset-io-wasm/pkg-web/asset_io_wasm.js";
import { parseBlob, summarize } from "./asset-io-wasm/js/driver.mjs";

await init();
const summary = summarize(await parseBlob(wasm, fileInput.files[0]));
```

`parseBlob` uses `Blob.slice(...).arrayBuffer()` Promises. It is tested with
Node's Blob; browser execution is not yet part of the automated checks.

[`demo.html`](demo.html) is a drag-and-drop page that parses a dropped file in
the browser and shows its summary and C2PA store size. Every read is an async
`Blob` slice. Build `pkg-web` (add `--features all-formats` for HEIF, WebP, GIF
and others), then run `python3 -m http.server -d asset-io-wasm 8000` and open
<http://localhost:8000/demo.html>.

## Scope and summary schema

This is a proof, not a published package. Web Workers, shared-memory threads
and npm packaging are out of scope.

The summary (`Structure.summaryJson()`) is not the C bindings' JSON schema.
Schema 1 includes:
- the container ID, media type, source size and trailing range;
- segment kinds, ranges, roles and subdivision flags;
- item kinds, encodings, sizes and extents;
- subasset geometry.

Byte offsets, lengths and sizes are decimal strings, so they keep u64
precision after `JSON.parse`. The native oracle and Wasm share the summary
code, so the tests compare parsing, not two serializers.
