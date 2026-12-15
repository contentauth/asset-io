Enabled by the `pdf` feature (also in `all-formats`). A PDF is found by content or
by the `pdf` extension; read it with `Asset::xmp` and `Asset::store`, and write it
with `Asset::write`, as for any container.
This is **not a general PDF parser, renderer, sanitizer, or C2PA validator**.

## Reading and Metadata Discovery

PDF 1.0-1.7 and 2.0 headers are recognized at byte zero. The reader follows
classic tables, cross-reference streams, hybrid-reference sections (a classic
table whose trailer's `/XRefStm` names a cross-reference stream for the objects
in object streams), and incremental `/Prev` chains,
resolving the current catalog's `/Metadata` and document-level `/AF` C2PA
association. Cross-reference streams remain compact tables; compressed object
streams are decoded on demand, with only one object stream cached during
parsing. It does not load the document, decode page content, or search for
metadata markers. Unreferenced and superseded XMP and attachments are not exposed;
the C2PA stores of earlier revisions are (see below).
Linearized PDFs may link forward through `/Prev`; repeated cross-reference offsets
are rejected as cycles, and the same revision and resource limits apply.

Each metadata stream, including those with an indirect `/Length`, is a segment holding
the stream's payload as it is in the file, and the item for XMP or the C2PA store. The
segments between them are other bytes, so the structure tiles the file. Parsing skips the
payloads; `Structure::xmp()` and `Structure::c2pa_store()` allocate only when called, and
decode Flate-compressed metadata at that point. A stream with no payload holds nothing to
expose, so it reads as absent.
The `pdf` feature enables the `flate` feature (`flate2` with its pure-Rust backend,
no native zlib).
FlateDecode and 8-bit single-component PNG predictors are supported; a
compressed stream's item has the transfer encoding `TransferEncoding::Zlib`, with its
predictor columns.
Single `/Crypt` filters with absent or null `/DecodeParms`, or a parameter
dictionary whose `/Name` is absent or `/Identity`, are supported as unencoded
data (`TransferEncoding::Identity`). Named non-Identity crypt filters are
rejected.

`Structure::read_item`, `read_range`, a `Sink`, and optional memory mapping
(`slice_item`) give streaming or borrowed access to **physical file bytes**. For
compressed metadata these are the encoded bytes, which is what a hash covers; the item's
`transfer()` is `TransferEncoding::Zlib` (with any PNG predictor columns), and `xmp()`,
`store()` and `read_content` decode it. Memory mapping retains its existing unsafe API and
file-stability requirements.

Only document-level C2PA stores associated through the catalog's `/AF` are
discovered. Page/object-level manifests and attachment-only stores without that
association are outside this first version. C2PA file specifications require
`/AFRelationship /C2PA_Manifest`. New file specifications include
`/Subtype /application#2Fc2pa`; legacy files may omit it, but an explicitly
conflicting subtype is rejected. For compatibility with legacy writers, the
associated embedded stream may omit `/Type /EmbeddedFile`; an explicitly
conflicting type is rejected. XMP streams still require `/Type /Metadata` and
`/Subtype /XML`.
A catalog lists one document-level C2PA store in `/AF`, the one with the active
manifest; more than one is rejected rather than concatenated. C2PA reads the stores
of all of a document's revisions as one store, so the reader also follows the
revisions back, and exposes each earlier revision's store as a C2PA item labelled
`superseded` (in a segment of ordinary data, so a hash of the file counts it as
such). `Structure::c2pa_item` is the latest store, and `Structure::c2pa_store` reads
all of them in order. A store that already holds everything before it, as one
written whole is, stands alone instead of being appended. A revision that adds more
than one store, or that cannot be read, contributes none, and does not fail the
document. The walk back ends at a revision whose catalog lists no store, so
`remove_c2pa` leaves a document with no store, and a store added after it starts
again; the removed stores remain in the file as ordinary data.

External metadata streams, other filter types/chains, and other predictor
layouts remain unsupported. Recognized
unsupported features return `Error::UnsupportedFeature`, not an empty metadata
result. Page/content streams are neither decoded nor executed.

## Encrypted Documents

Documents encrypted with the standard security handler are read when they open
without a password: with an empty user password, or an empty owner password,
as many documents that only restrict permissions are. Revisions 2 to 4 (RC4 and
AES-128, `V2` and `AESV2` crypt filters) and 5 and 6 (AES-256, `AESV3`) are
supported. A document that needs a password, or another security handler, is
`Error::UnsupportedFeature`. Permissions are not enforced.

Strings in ordinary objects and the data of object streams are decrypted as they
are read. Cross-reference streams and the encryption dictionary are not
encrypted. An encrypted metadata stream's item holds the encrypted bytes, which
is what a hash covers, and its transfer encoding is
`TransferEncoding::Unknown` with the crypt method (`RC4`, `AESV2` or `AESV3`).
`Structure::xmp`, `c2pa_store` and `read_content` decrypt it, then inflate it if
it is compressed. A stream with an Identity crypt filter, and XMP when
`/EncryptMetadata` is false, are not encrypted, and read as in any document.
C2PA 2.5 (A.4.1) requires a store embedded in an encrypted PDF to use an
Identity crypt filter.

A revision appended to an encrypted document keeps its encryption: the trailer
keeps `/Encrypt` and `/ID`, and every string in a new object is encrypted with
that object's key. New XMP is encrypted, unless the document leaves metadata
unencrypted. A new C2PA store is not: it has an Identity crypt filter, as C2PA
2.5 (A.4.1) requires, so it stays readable and its placeholder can be filled in
place with `patch_exact` or `patch_c2pa_store`. Crypt filters exist from
encryption version 4, so setting a C2PA store in a document encrypted with
version 1 or 2 is `Error::UnsupportedFeature`; XMP can still be set. Patching an
encrypted item in place is refused. The document is never decrypted as a whole:
its original bytes are copied unchanged. The structure a write returns reads the
new encrypted XMP without parsing the output again.

AES initialization vectors are derived from the object's key, its number and
the data, so writes are reproducible; identical data in the same object
encrypts identically. Some readers (pypdf) decrypt every stream with the
document's stream filter and ignore a stream's Identity crypt filter, so they
cannot read such a store; readers that follow ISO 32000-2 7.4.10, such as lopdf,
do.

The `pdf` feature uses the pure-Rust `md5`, `aes` and `sha2` crates for this.

## Resource Limits and Decompression Safety

Parsing is bounded to:

| Resource | Limit |
|----------|-------|
| Total cross-reference entries | 1,000,000 |
| Classic cross-reference entries | 100,000 |
| Revisions | 128 |
| Object resolutions | 4,096 |
| Nesting/reference depth | 32 |
| Syntax nodes | 100,000 |
| Tokens/names | 4,096 bytes |
| Syntax work | 16 MiB |
| Each structural stream, encoded and decoded | 8 MiB each |
| Cumulative structural input-plus-output decoding work | 32 MiB |
| Retained compact cross-reference data | 16 MiB |
| Metadata input / uncompressed retrieval | 256 MiB |
| Flate metadata output, including predictor row bytes | 64 MiB per retrieval |
| Predictor row size | 64 KiB |
| Object stream header entries | 100,000 |

Repeatedly decoding different object streams also consumes the cumulative
structural decoding budget. Returning a `Vec` necessarily allocates the
requested payload, but never the whole PDF. Retrieving compressed metadata reads the
encoded payload into memory (up to 256 MiB) before inflating it (up to 64 MiB).

The final `startxref` and `%%EOF` must occur within the last 1,024 bytes.
Limit violations and malformed/ambiguous structures return errors.

Checksum errors, incomplete streams, and trailing compressed data are rejected.
A narrow compatibility exception permits legacy **cross-reference** streams
ending in a zlib sync-flush marker without the final zlib trailer, only when
their decoded size exactly matches the declared table layout. Object and metadata
streams require full termination.

## Incremental Writing

A write is a `WritePlan`: the original bytes, copied unchanged, then an appended
revision. `set_xmp`, `remove_xmp`, `set_c2pa`, and `remove_c2pa` update the current
catalog. Newly written metadata streams are uncompressed. A no-change write is a
byte-for-byte copy. Because the plan is data, the output structure is known before
anything is written (`Structure::plan`), and it can be run by any driver. A stream the
catalog no longer points at is ordinary bytes in the output, so the planned structure
merges it into the bytes around it, as parsing the output does.

Catalog and trailer values, unrelated associated files, and unrelated named
attachments are preserved. Strings retain their byte values, although their
representation in rewritten dictionaries may change to hexadecimal.

C2PA embedding creates a file specification referenced by both catalog `/AF`
and `/Names /EmbeddedFiles`. Setting a store replaces the references to the one
before, which stays in the file as an earlier revision's store.

`set_c2pa(store)` writes only what `store` adds to the store the file already has.
`store` is the whole store, as a caller builds it for any container, and it must
begin with the manifests already in the file, byte for byte: the new revision's
store then holds the new manifests alone, and a reader combines it with the earlier
ones. Each save adds about the size of the new manifest, however many came before,
and the earlier manifests are never repeated. A store that adds nothing, or that
does not extend the existing one (the earlier manifests changed, or `store` is not
JUMBF), is refused with `Error::UnsupportedFeature`: the only way to write it would
be to repeat them. `as_update()` has no effect here. A store written before this
rule, whole in each revision, is read as the latest one alone. If the existing
store is not JUMBF, there are no manifests to repeat, and the new store is written
as it is. The first writer supports flat, sorted name trees
(including indirect dictionaries/arrays), not `/Kids` trees. Existing active
C2PA attachments must already be registered in that tree; annotation-only or
unregistered associations are not writable. Attachment-name collisions are
errors, not overwrites.

Parsing keeps a bounded editing context in the structure's attachment, not
document/page payloads. Preflight conservatively reserves the existing syntax, object,
cross-reference, and revision budgets for a subsequent parse. Appended classic
cross-reference offsets must fit ten decimal digits. Unsupported writes fail
before any destination bytes are changed. Ordinary I/O or processor errors can
leave a caller-provided stream partially written. A sink that stops the write
with an error does the same.

### Consolidating: Removing Earlier Stores

An appended revision cannot take anything out of the file, and C2PA reads the
stores of every revision as one store, so a store left in an earlier revision is
still part of it. An update that must remove earlier manifests (a redaction,
which zeroes or removes redacted content and may remove ingredient manifests)
asks for a consolidated write instead, with `containers::pdf::PdfUpdates`:

```rust,ignore
use asset_io::{containers::pdf::PdfUpdates, Updates};

let updates = Updates::new().set_c2pa(redacted_store).consolidate();
```

The output is a single revision. The objects of the document are copied as
they are, keeping their numbers (and so their encryption), except the C2PA
stores and file specifications of every revision, the catalog, which is
rewritten, the XMP stream when XMP is set or removed, and the old
cross-reference streams. Then come the new objects and one cross-reference
section: a classic table, or a cross-reference stream when objects are kept in
object streams or there are more than a classic table holds. The stream lists
only the objects that exist, whatever the trailer's `/Size` says. `set_c2pa` writes its store whole; `remove_c2pa` leaves no store.
A consolidated write requires setting or removing the C2PA store. To find every
store, it reads the catalog of every revision, including those before a store
was removed, and it fails if one cannot be read rather than leave a store it
did not find. The cross-reference data it needs is read at the time of the
write, so a parse does not keep it, and the structure a write returns can be
consolidated without parsing the output.

Nothing else is removed: objects that nothing references any more stay, and an
older copy of an object inside a kept object stream stays there, unreachable.
Earlier revisions are gone, so a PDF signature or linearization no longer
applies to the output; the signature and form checks below still refuse
signed documents. An object's bytes are found from the cross-reference entries:
each runs to where the next object or cross-reference section starts.

### Forms, Signatures, and Certification

Metadata edits and in-place patches reject non-null catalog `/Perms`
(permissions/certification), XFA forms, and populated signature fields.
Ordinary unsigned AcroForms, including empty signature fields, are preserved.

Field inspection follows `/Fields` and `/Kids`, including inherited `/FT`
and `/V`, with at most 32 levels and 4,096 visited fields under the shared
parser budgets. Malformed or over-budget trees block editing, not metadata
retrieval. This detects common signing structures; it is not signature validation.

### Destination Files

`Structure::write` takes any `Write` for its output; it does not create, truncate, sync or
replace files. To replace a file safely (including the source, or a hard link to it), write
to a temporary file in the same directory and rename it over the destination. The
output stream must be distinct from the source, and the source bytes must remain stable
during use. The source's length is checked against the parse, and a write that fails
before output (an unsupported document, a limit) changes nothing.

### Exact-Length Finalization and Removal

`Structure::patch_exact` allows **exact-length, uncompressed** XMP/C2PA payload
replacement only (the handler's `check_patch` refuses anything else, and a document that
cannot be edited, before a byte is written). Reserve the
final manifest's exact size, stream/hash the output, then patch only those
payload bytes. No zero-padding, PDF signature creation, manifest generation,
or C2PA cryptographic validation is performed. A real manifest must come from
the caller; arbitrary placeholder bytes are not a valid C2PA manifest.

To fill a C2PA placeholder, use `Structure::patch_c2pa_store` with the whole store,
the same store `set_c2pa` took. It patches the latest revision's store with what the
whole store adds to the earlier revisions' stores, which must be unchanged; a store
that alters them is refused. `patch_exact` takes the bytes of one item, the active
revision's addition alone.

Removal is **logical, not secure erasure**: historical metadata and attachments
remain in the original prefix. Page/object-level associations are not edited.

A C2PA data hash excludes the payload of the active revision's store stream, which
`Structure::c2pa_data_hash_exclusions` returns for the `c2pa_item`. The stores of
earlier revisions are ordinary bytes of the document they were signed with, so they
stay hashed; asking for a superseded store's exclusions is an error. Excluding the
`/Contents` of a PDF signature applied after C2PA signing is left to the caller.
These are byte ranges, **not PDF C2PA validation**.

## Tests and Benchmark

Run the PDF unit and integration tests and the synthetic payload-size benchmark
with:

```sh
cargo test --no-default-features --features pdf
cargo test --no-default-features --features pdf,memory-mapped
cargo bench --features pdf --bench pdf
```

It measures parsing, planning an edit and writing it, each separately from metadata
materialization.
