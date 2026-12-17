# asset-io application C bindings (ABI 1)

This package is a member of the `asset-io` Cargo workspace. It shares the
crate's version, minimum Rust version and lockfile, and like `asset-io` it enables
no container handlers by default. It is not published to crates.io; build it from
this repository.
It produces `libasset_io_c.{dylib,so,a}` (Windows: DLL/import library)
and an `rlib`. Applications in C/C++, Swift or Python can use the C ABI. This is
**not** a Rust handler/plugin ABI. There is no dynamic handler loading, registration
of foreign handlers, or registry sharing between separately loaded libraries.

## Reproducible builds

From the repository root (Rust 1.88+):

```sh
# No built-in handlers:
cargo build --locked -p asset-io-c
# JPEG and PNG only:
cargo build --locked -p asset-io-c --features jpeg,png
# All formats, optional core inspectors:
cargo build --locked -p asset-io-c --features all-formats,xmp,exif
```

The `jpeg`, `png`, `bmff`, `riff`, `svg`, `pdf`, `tiff`, `c2pa`, `gif`, `id3`, `zip`,
`all-formats`, `xmp`, `exif`, `memory-mapped`, `flate` and `brotli`
(transfer-encoding decoders) features forward to the `asset-io` features of the
same name. Inspector features compile core functionality; inspector-specific
methods are not currently exported. Query the registry rather than assuming
feature presence. A library built without container features can construct
registries but cannot parse any format.

The ZIP handler supports manifest read/write/patch through the existing ABI.
ZIP collection-hash range accessors are currently Rust-only; ordinary data/box
hash geometry is not the ZIP binding. OPC content-type declarations remain the
caller's responsibility.

`include/asset_io.h` is checked in and usable without Rust tooling by consumers.
`build.rs` uses pinned cbindgen 0.29.2 and verifies that the header matches source;
it writes normal generated output only under Cargo's build directory.
After changing declarations, regenerate and commit the header:

```sh
ASSET_IO_UPDATE_HEADER=1 cargo build --locked -p asset-io-c \
  --target-dir asset-io-c/target
cargo test --locked -p asset-io-c
cc -std=c11 -Wall -Wextra -Werror -Iasset-io-c/include \
  asset-io-c/examples/smoke.c -Lasset-io-c/target/debug -lasset_io_c \
  -Wl,-rpath,"$PWD/asset-io-c/target/debug" -o asset-io-c/target/c-smoke
asset-io-c/target/c-smoke
```

Run the C binding tests with no handlers and with every feature (the
repository's `make test` also runs these):

```sh
cargo test --locked -p asset-io-c
cargo test --locked -p asset-io-c --all-features
# or
make test-c-ffi
```

The explicit `--target-dir` makes the linker example independent of global Cargo
target-directory settings. The linker example works on macOS/Linux. Windows consumers must supply their
platform's DLL search path/import library configuration. When linking the static
library on Windows, define `ASSET_IO_STATIC` before including the header. For
runtime symbol lookup without import/export annotations, define
`ASSET_IO_DYNAMIC_LOADING=1`.

## Errors, ownership and safety contract

Pointer-returning operations return NULL on failure. Status operations return 0
on success, -1 on error. `asset_io_last_error()` returns a newly owned buffer of
UTF-8 `Variant: details`, or NULL if no error has occurred on this thread.
Errors remain until replaced by another error; success does **not** clear them.
Read the error immediately after a failure. Error access itself does not clear it.
Rust unwinding panics are caught at operation boundaries; allocator aborts,
`panic=abort`, invalid C memory, and exceptions unwinding through C callbacks
cannot be recovered.

All returned handles, including error and JSON buffers, must be freed exactly once
using **this originating library's** `asset_io_free`. Do not use C `free`, dereference
opaque handles, or pass them to another copy of the library. cimpl 0.4.1 tracks
types, live borrows, and freed IDs: null/wrong-type/stale handles fail rather than
becoming Rust references. Freeing NULL succeeds. Handle copies do not add owners.

`asset_io_buffer_data` borrows contiguous bytes until that buffer is freed; it
requires a writable `size_t*`. Empty successful buffers have length zero and a
non-NULL pointer (never dereference it). Buffers are immutable. Never free a buffer
concurrently with reading its borrowed storage. All non-handle C pointers must
point to valid, appropriately sized memory; the library can validate null/length
and UTF-8 but cannot prove arbitrary addresses valid. Zero-length input may be NULL.
Format strings are NUL-terminated UTF-8, or NULL for detection.

Registry, structure and buffer operations borrow immutable handles. Asset I/O and
update mutations take exclusive tracked borrows. Concurrent incompatible borrows
fail. Callbacks must not reenter I/O on their active asset or mutate
handles used by the outer call; borrow conflicts are errors. As in cimpl, freeing
an actively borrowed handle invalidates its ID immediately but defers destruction
until the outer operation releases its guard. It does not cancel the operation:
the callback context must still remain live until that operation returns.
Do not free handles from callbacks unless you deliberately want this behavior.
Do not use handles
across `fork`. External synchronization is required for caller-owned memory.

Memory parsing copies input once, allowing caller input to be released immediately.
Callback parsing **never** copies the whole source. The callback function, context,
and underlying immutable input must remain valid until the asset is freed.
Operations invoke callbacks synchronously on the calling thread, not a worker;
if an asset moves between threads its context must support this. A read-at callback
may return short positive reads (retried by core readers), negative for failure;
zero before the advertised size is unexpected EOF. It must never return more than
requested and must initialize every byte it reports. No callbacks occur after
free or after an operation returns, except during subsequent operations on the asset.

Streaming output is delivered once in ordered tagged chunks, with no output-sized
allocation. The callback must consume/hash/copy the entire borrowed chunk before
returning 0; any nonzero result fails the operation. Partial output must be discarded
on failure. The chunk's pointer is invalid after the callback. Use `asset_io_plan`
first when hashing needs complete output geometry. All offsets start at output
byte zero. The output stream must not overwrite the callback source during writing.
`asset_io_read_stream` provides the same tagged callback for source bytes, for
read-side hashing, using bounded memory. Its offsets/segment IDs describe the
original source, not planned output. `asset_io_read_range` copies an arbitrary
validated source range into an owned buffer, subject to the core's 256 MiB limit.

## Coverage and inspection schema

The header exports registry creation/format aliases, explicit/detected memory or
read-at parsing, tagged source streaming, bounded range reads, independent structure snapshots,
item extraction (`asset_io_item_bytes`: `decoded=0` gives the stored bytes, which
are what a hash covers; `decoded=1` gives the content with the item's `transfer`
undone),
logical XMP/C2PA store extraction, JUMBF UUID extraction, XMP/C2PA keep/set/remove,
remove-all, BMFF update-manifest hint, output planning,
memory writing, tagged streaming writing, and caller-driven operations for
parsing, reading, planning, writing and C2PA patching.

## Caller-driven operations

The `asset_io_op_*` functions run an operation with every byte of I/O done by
the caller, and no callbacks. The library never calls back into the
application, so reads can be serviced from any I/O model: a blocking `pread`, an
awaited network range request, or bytes already in memory.

Create an operation from a registry or a structure. A structure is the
source-free form of an asset. Take one from `asset_io_asset_structure` or from a
finished parse operation.

| Function | Reads | Writes | Result |
|---|---|---|---|
| `asset_io_op_parse(registry, format, size)` | source | — | structure |
| `asset_io_op_item_bytes(structure, index, decoded)` | source | — | buffer |
| `asset_io_op_c2pa_store(structure)` | source | — | buffer, or `NotFound` |
| `asset_io_op_plan(structure, updates)` | source | — | planned structure |
| `asset_io_op_write(structure, updates)` | source | output, from offset 0 | output structure |
| `asset_io_op_patch_c2pa(structure, store, len)` | asset | same asset, at absolute offsets | — |

Then call `asset_io_op_step` until it returns `ASSET_IO_EVENT_DONE` or -1:

```c
for (;;) {
    int event = asset_io_op_step(op);
    if (event == ASSET_IO_EVENT_READ) {
        uint64_t offset; size_t min, max, capacity;
        asset_io_op_read_request(op, &offset, &min, &max);
        uint8_t *buf = asset_io_op_read_buffer(op, &capacity);  /* capacity == max */
        size_t n = read_at(source, offset, buf, max);           /* your I/O */
        asset_io_op_read_commit(op, n);
    } else if (event == ASSET_IO_EVENT_WRITE) {
        size_t len, segment; uint64_t offset; uint32_t role;
        const uint8_t *data = asset_io_op_write_data(op, &len, &offset, &segment, &role);
        write_at(output, offset, data, len);                    /* and hash it */
    } else if (event == ASSET_IO_EVENT_DONE) {
        break;
    } else if (event != ASSET_IO_EVENT_YIELD) {
        /* -1: read asset_io_last_error() */
        break;
    }
}
asset_io_free(op);
```

- **READ:** supply at least `min` and at most `max` bytes from `offset`, either
  by filling the borrowed buffer and committing, or by copying with
  `asset_io_op_read_supply`. Fewer than `min` is an unexpected end of the
  source. Stepping with a read pending fails and leaves the read pending.
  The buffer from `asset_io_op_read_buffer` is memory the library owns and lends
  you. Write at most `capacity` bytes into it, and call it once per read, since
  each call zeroes it again. The pointer is invalid after the commit or supply
  call, the next step, or `asset_io_free(op)`.
- **WRITE:** the bytes are borrowed until the next step. Each event lies in one
  segment and role; offsets and tags match `asset_io_write_stream`. A patch's
  writes are at absolute offsets of the asset being patched, with the segment
  and role of their first byte. A patch makes all its reads before its first
  write, and a store of the wrong size fails before any write.
- **YIELD:** no I/O is needed; step again when convenient.
- **DONE:** take the result once with `asset_io_op_take_structure` or
  `asset_io_op_take_buffer`. Stepping again returns DONE.
- **Host failure:** if your read or write fails, call
  `asset_io_op_fail(op, message)`. Later steps and takes then fail with an
  `Io` error carrying the message.

Errors are final, except stepping with a read pending. Free an operation at any
time to cancel it. An operation keeps its own references to the registry,
structure, updates and patch data, so those handles can be freed while it runs.
It shares the updates until planning finishes; changing them before then fails
with `InUse`. An operation may move between threads but must be used by one
thread at a time; concurrent use fails rather than racing.
[`examples/threaded_ops.c`](examples/threaded_ops.c) steps operations on one
thread while a worker thread does every read and write:

```sh
cc -std=c11 -pthread -Iasset-io-c/include asset-io-c/examples/threaded_ops.c \
  -Lasset-io-c/target/debug -lasset_io_c -Wl,-rpath,"$PWD/asset-io-c/target/debug" \
  -o asset-io-c/target/threaded-ops
asset-io-c/target/threaded-ops tests/fixtures/Designer.jpeg out.jpg
```

The structure a write or plan returns lists the items it writes before the
items it keeps, so its item indices can differ from a parse of the output.
Find items by kind, or parse the output, before using indices from it.

`asset_io_structure_json` returns UTF-8 JSON, **not NUL terminated**. Copy the bytes
or parse with a length-aware JSON API. Schema version `schema: 1` contains:

* `container`, `media_type`, `size`; nullable `trailing` range.
* `segments`: declaration/file order; `kind` is the exact core string (`preamble`,
  `metadata`, `media_data`, `other`); `range`, `regions`, `subdivides`, lossless
  `name`, and nullable container-defined `box_name`.
* Names: `{type:"none"}`, `{type:"marker",value:u8}`,
  `{type:"fourcc",bytes:[u8;4]}`, `{type:"id",value:u64}`. Future core variants
  are explicitly tagged `future` with their debug representation, never flattened.
* `items`: declaration order (indices used for extraction); `kind` (`xmp`, `exif`,
  `c2pa`, `embedded_asset`, `other`), `category` (`metadata`, `asset`, `other`),
  `encoding` (`xml`, `tiff`, `jumbf`, `iso_bmff`, `asset`, `unknown`); `transfer`,
  how the stored bytes wrap the content: `{type:T}` with `T` one of `identity`,
  `base64`, `zlib`, `deflate`, `gzip`, `brotli`, `unknown`; `zlib` adds
  `png_predictor_columns` (u32 or null) and `unknown` adds `name`, the format's
  own label (future kinds keep the `type` field). Decoding with `decoded=1` needs
  the library's `flate`/`brotli` features and fails with `UnsupportedFeature`
  otherwise; nullable
  `label`, `media_type`, `jumbf_type` (16-byte array), `native_type` (a `name`),
  `native_id` and `uri`; `relations` (`kind`, `native` as a 4-byte array, and the
  `target` item's `native_id`); stored `size`; and `extents` with owning `segment`
  index and `range`.
* `subassets`: `range`, `[segment_start,segment_end)` indices, nullable
  `media_type`, `primary`.
* `regions`: all stored regions in order, with `segment`, `role`, `range`.
  Roles are integer 0=header, 1=payload, 2=trailer.
* Every range is `{offset:u64,length:u64}`. JSON consumers must preserve 64-bit
  integers (do not round through IEEE-754 doubles). Unknown fields may be added.

Snapshots retain no source and survive freeing assets/updates/registries.
Planned snapshots describe future output, not readable source bytes.
`asset_io_item_jumbf_type` returns the same recorded UUID for an item, and
`NotFound` when the container recorded none (it reads nothing).

Set replaces the first matching item and drops other matching items as defined
by the core. Metadata kind 2 is the C2PA manifest store; other JUMBF (kind
`other`, encoding `jumbf`) is never changed. In JPEG a store must have the C2PA
store superbox type. `remove_all` resets the builder
to the core's remove-all state, including container-specific metadata defaults;
later explicit setters override the corresponding metadata choice.
Missing logical metadata is `NotFound`; multiple unrelated stores remain
`Ambiguous`, not silently selected. Empty stored payload is not missing metadata.

Not exported: custom handler registration/traits, futures/tasks/execution stepping,
borrowed write-plan steps/relocation internals, lazy hierarchy walking/subdivision,
read-side sink filtering, in-place patching, Rust extension
options (e.g. BMFF merkle options), inspector-specific EXIF/XMP/thumbnail helpers,
or direct memory-mapped-file constructors. The forwarding switches alone do not
imply these APIs exist. Core limits/errors and each container's support/refusal
semantics are preserved; there is no fallback implementation for unsupported work.
