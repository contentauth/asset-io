# Test Fixtures

This is the shared fixture corpus. Container integration tests, cross-container
tests and the C binding tests all use these files, so the binary assets are not
duplicated; core tests use synthetic handlers instead.

This directory contains a minimal set of JPEG test files for the asset-io library.

## Committed Fixtures (3 files, ~1.1 MB)

The following fixtures are committed to the repository:

- **Designer.jpeg** (127KB) - Small image with JUMBF only
- **FireflyTrain.jpg** (161KB) - Small image with both XMP and JUMBF
- **P1000708.jpg** (810KB) - Medium camera photo with XMP only

These three files cover the core test cases:
- JUMBF-only metadata
- XMP-only metadata  
- Both XMP and JUMBF together

## Synthetic PDF Fixture

The synthetic `pdf_metadata.pdf` fixture contains an uncompressed XMP stream and
a document-level C2PA attachment association using classic cross-reference
tables. Its `manifest` payload is a placeholder, not a valid C2PA manifest. It is
used directly by the PDF integration tests and can seed the parsing fuzzer.

## Encrypted PDF Fixtures

`pdf_rc4_40.pdf`, `pdf_rc4_128.pdf`, `pdf_aes_128.pdf`, `pdf_aes_256.pdf`,
`pdf_aes_256_r5.pdf`, `pdf_rc4_owner.pdf` and `pdf_aes_256_owner.pdf` are
synthetic one-page PDFs, each with an XMP stream and a placeholder C2PA store,
encrypted by [pypdf](https://pypdf.readthedocs.io/) with the standard security
handler. They open without a password: the `_owner` files with an empty owner
password, the others with an empty user password.
`unsupported/pdf_password.pdf` needs a password, so it is kept out of the
directory the conformance test reads. `make_pdf_encrypted.py` regenerates them;
pypdf, an independent implementation, made them, so the reader is not tested
against its own encryptor.

## TIFF Reference Fixture

`tiff_multipage.tif` is the unmodified `sdk/tests/fixtures/MultiPage.tif` from
[contentauth/c2pa-rs at fea8d1c5ac4f37cc2e258dc65a045ddb47c5b17b](https://github.com/contentauth/c2pa-rs/blob/fea8d1c5ac4f37cc2e258dc65a045ddb47c5b17b/sdk/tests/fixtures/MultiPage.tif),
used under that repository's MIT OR Apache-2.0 license. It exercises the TIFF
handler's real multi-page metadata lifecycle in addition to synthetic classic
TIFF, BigTIFF, and DNG cases.

## ZIP Reference Fixture

`zip_reference.zip` is the unmodified `sdk/tests/fixtures/sample1.zip` from
[contentauth/c2pa-rs at 02d97399cb0946a9aa6f389dc37aa34bc5a9903f](https://github.com/contentauth/c2pa-rs/blob/02d97399cb0946a9aa6f389dc37aa34bc5a9903f/sdk/tests/fixtures/sample1.zip),
used under that repository's MIT OR Apache-2.0 license. Tests compare collection
hash geometry against the exact entry and central-directory ranges asserted by
c2pa-rs, and run the shared metadata lifecycle conformance checks.

## Extended Fixtures (Optional)

For more comprehensive testing, you can use a larger fixture set by setting the `JUMBF_TEST_FIXTURES` environment variable to point to an extended directory:

```bash
export JUMBF_TEST_FIXTURES=/path/to/extended/fixtures
cargo run --example test_fixtures --features test-utils
```

This allows you to test against a broader set of images without committing large files to the repository.

## Embedding Fixtures

For fast CI tests and no file I/O overhead, you can compile small fixtures directly into the test binary:

```bash
cargo test --features embed-fixtures
```

This embeds the smallest fixtures (<1MB) into the binary while larger files still use file I/O.

## Adding New Fixtures

To add a new fixture:

1. Add the file to `tests/fixtures/`
2. Add it to the `define_fixtures!` macro in `tests/common/mod.rs`
3. Specify the format (e.g., "image/jpeg")

Example:
```rust
define_fixtures!(
    MY_NEW_TEST => ("my_test.jpg", "image/jpeg"),
    // ... existing fixtures
);
```

## Using in Tests

```rust
use asset_io::test_utils::*;

// Use predefined constants
let path = fixture_path(FIREFLY_TRAIN);

// Or get test streams (embedded or file-based)
let (format, input, output) = create_test_streams(CAPTURE)?;

// List all available fixtures
let all_fixtures = list_fixtures()?;
```
