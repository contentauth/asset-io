// Copyright 2026 Adobe. All rights reserved.
// This file is licensed to you under the Apache License,
// Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
// or the MIT license (http://opensource.org/licenses/MIT),
// at your option.

// Unless required by applicable law or agreed to in writing,
// this software is distributed on an "AS IS" BASIS, WITHOUT
// WARRANTIES OR REPRESENTATIONS OF ANY KIND, either express or
// implied. See the LICENSE-MIT and LICENSE-APACHE files for the
// specific language governing permissions and limitations under
// each license.

//! Reading PDF metadata, on synthetic documents built here. The cases are those of the
//! 0.1 suite; `Asset` below is a thin stand-in for what they called.

#![cfg(feature = "pdf")]

mod pdf_support;
use std::io::{Cursor, Read, Seek, SeekFrom};

use asset_io::{Error, HandlerRegistry, ItemKind, Segment, SegmentKind, TransferEncoding};
use pdf_support::*;

#[test]
fn detects_pdf_and_extracts_exact_payload_ranges() {
    let mut pdf = metadata_pdf();
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes.clone())).unwrap();
    assert_eq!(asset.structure().media_type(), "application/pdf");
    assert_eq!(
        HandlerRegistry::new()
            .with_handler(asset_io::containers::pdf::PdfHandler)
            .extension_for("application/pdf"),
        Some("pdf")
    );
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
    let structure = asset.structure();
    let mut end = 0;
    for (i, segment) in structure.segments().iter().enumerate() {
        let range = segment.location();
        assert_eq!(range.offset, end);
        end = range.end_offset();
        let id = asset_io::SegmentId::from_index(i).unwrap();
        if structure.items_in(id).any(|e| e.kind() == ItemKind::Xmp) {
            assert!(segment.is_type(SegmentKind::Metadata));
            assert_eq!(&pdf.bytes[range.offset as usize..end as usize], b"<xmp/>");
        }
    }
    assert_eq!(end, pdf.bytes.len() as u64);
}

#[test]
fn corrupt_or_truncated_flate_manifests_fail_instead_of_returning_partial_data() {
    let payload: Vec<u8> = (0..4096u32).map(|i| (i * 31 % 251) as u8).collect();
    let good = deflate(&payload);
    let mut checksum = good.clone();
    *checksum.last_mut().unwrap() ^= 1;
    let mut trailing = good.clone();
    trailing.extend_from_slice(b"junk");
    let mut corrupt = good.clone();
    corrupt[good.len() / 2] ^= 0xff;
    for (name, stored) in [
        ("truncated", good[..good.len() - 6].to_vec()),
        ("no trailer", good[..good.len() - 4].to_vec()),
        ("checksum", checksum),
        ("trailing data", trailing),
        ("corrupt", corrupt),
    ] {
        let mut pdf = metadata_pdf();
        pdf.stream(
            5,
            &format!(
                "/Type /EmbeddedFile /Length {} /Filter /FlateDecode",
                stored.len()
            ),
            &stored,
        );
        pdf.finish("/Root 1 0 R");
        let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
        assert!(
            matches!(asset.jumbf(), Err(Error::InvalidFormat(_))),
            "{name}"
        );
        assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
    }
}

#[test]
fn flate_manifest_size_limit_is_bounded() {
    let mut pdf = metadata_pdf();
    let stored = deflate(&vec![0u8; 65 * 1024 * 1024]);
    pdf.stream(
        5,
        &format!(
            "/Type /EmbeddedFile /Length {} /Filter /FlateDecode",
            stored.len()
        ),
        &stored,
    );
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert!(matches!(asset.jumbf(), Err(Error::InvalidFormat(_))));
}

#[test]
fn identity_crypt_metadata_is_unencoded() {
    for filter in ["/Crypt", "[/Crypt]"] {
        for parameters in [
            "",
            "/DecodeParms null",
            "/DecodeParms << >>",
            "/DecodeParms << /Name /Identity >>",
            "/DecodeParms << /Type /CryptFilterDecodeParms >>",
            "/DecodeParms << /Type /CryptFilterDecodeParms /Name /Identity >>",
            "/DecodeParms [null]",
            "/DecodeParms [<< /Name /Identity >>]",
        ] {
            let mut pdf = metadata_pdf();
            for (id, dictionary, payload) in [
                (2, "/Type /Metadata /Subtype /XML", b"<xmp/>".as_slice()),
                (
                    5,
                    "/Type /EmbeddedFile /Subtype /application#2Fc2pa",
                    b"manifest".as_slice(),
                ),
            ] {
                pdf.stream(
                    id,
                    &format!(
                        "{dictionary} /Length {} /Filter {filter} {parameters}",
                        payload.len()
                    ),
                    payload,
                );
            }
            pdf.finish("/Root 1 0 R");
            let mut asset = Asset::from_source(Cursor::new(pdf.bytes.clone())).unwrap();
            assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
            assert_eq!(
                asset.jumbf().unwrap().as_deref(),
                Some(b"manifest".as_slice())
            );
            for (kind, payload) in [
                (ItemKind::Xmp, b"<xmp/>".as_slice()),
                (ItemKind::C2pa, b"manifest".as_slice()),
            ] {
                let item = asset.structure.require_item(kind).unwrap();
                assert_eq!(*item.transfer(), TransferEncoding::Identity);
                assert_eq!(
                    asset.structure.read_item(&mut asset.source, item).unwrap(),
                    payload
                );
                assert_eq!(
                    asset
                        .structure
                        .read_content(&mut asset.source, item)
                        .unwrap(),
                    payload
                );
            }
            let mut output = Vec::new();
            asset.write(&mut output, &asset_io::Updates::new()).unwrap();
            assert_eq!(output, pdf.bytes);
        }
    }
}

#[test]
fn crypt_filters_reject_encryption_and_malformed_parameters() {
    for (extra, unsupported) in [
        ("/DecodeParms << /Name /StdCF >>", true),
        ("/DecodeParms [<< /Name /EncryptedFile >>]", true),
        ("/DecodeParms << /Name (Identity) >>", false),
        ("/DecodeParms << /Name 1 >>", false),
        ("/DecodeParms << /Type /Other /Name /Identity >>", false),
        ("/DecodeParms /Identity", false),
    ] {
        for (id, dictionary, payload) in [
            (2, "/Type /Metadata /Subtype /XML", b"<xmp/>".as_slice()),
            (5, "/Type /EmbeddedFile", b"manifest".as_slice()),
        ] {
            let mut pdf = metadata_pdf();
            pdf.stream(
                id,
                &format!(
                    "{dictionary} /Length {} /Filter /Crypt {extra}",
                    payload.len()
                ),
                payload,
            );
            pdf.finish("/Root 1 0 R");
            let error = parse_error(pdf.bytes);
            if unsupported {
                assert!(matches!(error, Error::UnsupportedFeature(_)), "{extra}");
            } else {
                assert!(matches!(error, Error::InvalidFormat(_)), "{extra}");
            }
        }
    }
}

#[test]
fn identity_crypt_seed_conforms() {
    let bytes = include_bytes!("../fuzz/seeds/fuzz_parse/pdf_identity_crypt.pdf");
    let mut asset = Asset::from_source(Cursor::new(bytes.as_slice())).unwrap();
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
    asset_io::testing::Conformance::new(std::sync::Arc::new(asset_io::containers::pdf::PdfHandler))
        .check("PDF Identity Crypt", bytes);
}

#[test]
fn flate_metadata_is_decoded_only_on_request() {
    let mut pdf = metadata_pdf();
    for (id, dictionary, payload) in [
        (
            2,
            "/Type /Metadata /Subtype /XML",
            b"<compressed-xmp/>".as_slice(),
        ),
        (5, "/Type /EmbeddedFile", b"compressed manifest".as_slice()),
    ] {
        let data = deflate(payload);
        pdf.stream(
            id,
            &format!(
                "{dictionary} /Length {} /Filter [/FlateDecode] /DecodeParms [null]",
                data.len()
            ),
            &data,
        );
    }
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(
        asset.xmp().unwrap().as_deref(),
        Some(b"<compressed-xmp/>".as_slice())
    );
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"compressed manifest".as_slice())
    );
    // The items are the stored (compressed) bytes, with their transfer encoding.
    let flate = TransferEncoding::Zlib {
        png_predictor_columns: None,
    };
    for (kind, content) in [
        (ItemKind::Xmp, b"<compressed-xmp/>".as_slice()),
        (ItemKind::C2pa, b"compressed manifest".as_slice()),
    ] {
        let item = asset.structure.require_item(kind).unwrap();
        assert_eq!(*item.transfer(), flate);
        let stored = asset.structure.read_item(&mut asset.source, item).unwrap();
        assert_eq!(stored, deflate(content));
        assert_eq!(
            asset
                .structure
                .read_content(&mut asset.source, item)
                .unwrap(),
            content
        );
    }

    // PNG predictor rows: the columns are recorded and the rows undone.
    let mut pdf = metadata_pdf();
    let rows = deflate(&[0, b'a', b'b', b'c', 2, 0, 0, 0]);
    pdf.stream(
        2,
        &format!(
            "/Type /Metadata /Subtype /XML /Length {} /Filter /FlateDecode \
             /DecodeParms << /Predictor 12 /Columns 3 >>",
            rows.len()
        ),
        &rows,
    );
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    let item = asset.structure.require_item(ItemKind::Xmp).unwrap();
    assert_eq!(
        *item.transfer(),
        TransferEncoding::Zlib {
            png_predictor_columns: Some(3)
        }
    );
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"abcabc".as_slice()));

    let mut pdf = metadata_pdf();
    pdf.stream(
        2,
        "/Type /Metadata /Subtype /XML /Length 7 /Filter /FlateDecode",
        b"invalid",
    );
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert!(matches!(asset.xmp(), Err(Error::InvalidFormat(_))));
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
}

#[test]
fn compressed_cross_references_support_predictors_and_legacy_sync_flush() {
    for predictor in [false, true] {
        for sync_flush in [false, true] {
            let mut pdf = metadata_pdf();
            pdf.finish_stream("/Root 1 0 R", &[], predictor, sync_flush);
            let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
            assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
            assert_eq!(
                asset.jumbf().unwrap().as_deref(),
                Some(b"manifest".as_slice())
            );
        }
    }
}

#[test]
fn compact_xref_table_handles_customer_scale_without_expanding_objects() {
    let mut pdf = metadata_pdf();
    pdf.highest_id = 196_127;
    pdf.finish_stream("/Root 1 0 R", &[], true, false);
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut asset = Asset::from_source(Counted {
        source: Cursor::new(pdf.bytes),
        read: read.clone(),
    })
    .unwrap();
    assert!(read.get() < 64 * 1024, "read {} bytes", read.get());
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
}

#[test]
fn compressed_object_stream_resolves_catalog_file_spec_and_integer_length() {
    let mut pdf = metadata_pdf();
    let objects = [
        (1, "<< /Type /Catalog /Metadata 2 0 R /AF [4 0 R] >>"),
        (3, "6"),
        (
            4,
            "<< /Subtype /application#2Fc2pa /AFRelationship /C2PA_Manifest /EF << /F 5 0 R >> >>",
        ),
    ];
    let mut header = String::new();
    let mut body = String::new();
    for (id, value) in objects {
        header.push_str(&format!("{id} {} ", body.len()));
        body.push_str(value);
        body.push(' ');
    }
    let data = deflate(format!("{header}{body}").as_bytes());
    pdf.stream(
        6,
        &format!(
            "/Type /ObjStm /N 3 /First {} /Length {} /Filter /FlateDecode",
            header.len(),
            data.len()
        ),
        &data,
    );
    pdf.finish_stream(
        "/Root 1 0 R",
        &[(1, 6, 0), (3, 6, 1), (4, 6, 2)],
        false,
        false,
    );
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
}

#[test]
fn unreferenced_object_streams_are_never_decompressed() {
    let mut pdf = metadata_pdf();
    let data = deflate(&vec![b'x'; 9 * 1024 * 1024]);
    pdf.stream(
        6,
        &format!(
            "/Type /ObjStm /N 1 /First 4 /Length {} /Filter /FlateDecode",
            data.len()
        ),
        &data,
    );
    pdf.finish_stream("/Root 1 0 R", &[], false, false);
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
}

#[test]
fn rejects_object_stream_bomb_before_parsing_its_objects() {
    let mut pdf = metadata_pdf();
    let data = deflate(&vec![b'x'; 8 * 1024 * 1024 + 1]);
    pdf.stream(
        6,
        &format!(
            "/Type /ObjStm /N 1 /First 4 /Length {} /Filter /FlateDecode",
            data.len()
        ),
        &data,
    );
    pdf.finish_stream("/Root 1 0 R", &[(1, 6, 0)], false, false);
    assert!(parse_error(pdf.bytes)
        .to_string()
        .contains("decoded stream size limit"));
}

#[test]
fn rejects_wrong_compressed_object_identity_and_container_cycles() {
    for container in [1, 6] {
        let mut pdf = metadata_pdf();
        let data = deflate(b"99 0 << /Type /Catalog >>");
        pdf.stream(
            6,
            &format!(
                "/Type /ObjStm /N 1 /First 5 /Length {} /Filter /FlateDecode",
                data.len()
            ),
            &data,
        );
        pdf.finish_stream("/Root 1 0 R", &[(1, container, 0)], false, false);
        assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
    }
}

#[test]
fn mixed_classic_and_stream_revisions_preserve_latest_object_semantics() {
    let mut pdf = metadata_pdf();
    let previous = pdf.finish_stream("/Root 1 0 R", &[], true, false);
    pdf.entries.clear();
    pdf.object(1, 0, b"<< /Type /Catalog >>");
    pdf.finish(&format!("/Prev {previous}"));
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert!(asset.xmp().unwrap().is_none());
    assert!(asset.jumbf().unwrap().is_none());

    let mut pdf = metadata_pdf();
    let previous = pdf.finish("/Root 1 0 R");
    pdf.stream(2, "/Type /Metadata /Subtype /XML /Length 3", b"new");
    pdf.finish_stream(&format!("/Prev {previous}"), &[], false, false);
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"new".as_slice()));
}

#[test]
fn forward_prev_offsets_are_supported_without_allowing_cycles() {
    for cyclic in [false, true] {
        let mut pdf = metadata_pdf();
        let first = pdf.finish("/Root 1 0 R /Prev 0000000000");
        pdf.entries.clear();
        let extra = if cyclic {
            format!("/Root 1 0 R /Prev {first}")
        } else {
            "/Root 1 0 R".to_string()
        };
        let main = pdf.finish(&extra);
        assert!(main > first);
        let key = b"/Prev ";
        let start = pdf.bytes.windows(key.len()).position(|v| v == key).unwrap() + key.len();
        pdf.bytes[start..start + 10].copy_from_slice(format!("{main:010}").as_bytes());
        pdf.bytes
            .extend_from_slice(format!("startxref\n{first}\n%%EOF\n").as_bytes());

        if cyclic {
            assert!(parse_error(pdf.bytes)
                .to_string()
                .contains("cyclic Prev chain"));
        } else {
            let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
            assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
            assert_eq!(
                asset.jumbf().unwrap().as_deref(),
                Some(b"manifest".as_slice())
            );
        }
    }
}

#[test]
fn legacy_embedded_streams_may_omit_type_but_not_declare_a_wrong_type() {
    for stream_type in ["", "/Type /EmbeddedFile", "/Type /Metadata"] {
        let mut pdf = metadata_pdf();
        pdf.stream(5, &format!("{stream_type} /Length 8"), b"manifest");
        pdf.finish("/Root 1 0 R");
        if stream_type == "/Type /Metadata" {
            assert!(parse_error(pdf.bytes)
                .to_string()
                .contains("unexpected metadata stream type"));
        } else {
            let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
            assert_eq!(
                asset.jumbf().unwrap().as_deref(),
                Some(b"manifest".as_slice())
            );
        }
    }
}

#[test]
fn legacy_c2pa_file_specifications_may_omit_subtype_but_not_conflict() {
    for subtype in ["", "/Subtype /application#2Fc2pa", "/Subtype /text#2Fplain"] {
        let mut pdf = metadata_pdf();
        pdf.object(
            4,
            0,
            format!("<< {subtype} /AFRelationship /C2PA_Manifest /EF << /F 5 0 R >> >>").as_bytes(),
        );
        pdf.finish("/Root 1 0 R");
        if subtype == "/Subtype /text#2Fplain" {
            assert!(parse_error(pdf.bytes).to_string().contains("wrong subtype"));
        } else {
            let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
            assert_eq!(
                asset.jumbf().unwrap().as_deref(),
                Some(b"manifest".as_slice())
            );
        }
    }
}

fn sparse_xref_document(dictionary: &str, data: &[u8]) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, 0, b"<< /Type /Catalog >>");
    let offset = pdf.bytes.len();
    let encoded = deflate(data);
    pdf.stream(
        2,
        &format!(
            "/Type /XRef /Root 1 0 R /Filter /FlateDecode /Length {} {dictionary}",
            encoded.len()
        ),
        &encoded,
    );
    pdf.bytes
        .extend_from_slice(format!("startxref\n{offset}\n%%EOF\n").as_bytes());
    pdf.bytes
}

#[test]
fn sparse_xrefs_and_zero_width_type_fields_are_supported() {
    let bytes = sparse_xref_document("/Size 3 /W [0 4 2] /Index [1 1]", &[0, 0, 0, 9, 0, 0]);
    let mut asset = Asset::from_source(Cursor::new(bytes)).unwrap();
    assert!(asset.jumbf().unwrap().is_none());
}

#[test]
fn malformed_compressed_xrefs_fail_explicitly() {
    for dictionary in [
        "/Size 3 /W [9 0 0] /Index [1 1]",
        "/Size 3 /W [0 0 0] /Index [1 1]",
        "/Size 3 /W [1 4] /Index [1 1]",
        "/Size 3 /W [1 4 2] /Index [1]",
        "/Size 3 /W [1 4 2] /Index [1 1 1 1]",
        "/Size 3 /W [1 4 2] /Index [3 1]",
        "/Size 3 /W [1 4 2] /Index [18446744073709551615 2]",
        "/Size 3 /W [1 4 2] /Index [1 2]",
        "/Size 3 /W [1 4 2] /Index [1 1] /Encrypt 9 0 R",
        "/Size 3 /W [1 4 2] /Index [1 1] /XRefStm 9",
    ] {
        assert!(
            Asset::from_source(Cursor::new(sparse_xref_document(
                dictionary,
                &[1, 0, 0, 0, 9, 0, 0]
            )))
            .is_err(),
            "{dictionary}"
        );
    }
    let bytes = sparse_xref_document("/Size 3 /W [1 4 2] /Index [1 1]", &[9, 0, 0, 0, 9, 0, 0]);
    assert!(matches!(parse_error(bytes), Error::InvalidFormat(_)));
}

#[test]
fn compact_xref_entry_limit_is_exact() {
    for count in [1_000_000, 1_000_001] {
        let mut pdf = Pdf::new();
        pdf.object(1, 0, b"<< /Type /Catalog >>");
        pdf.highest_id = count - 2;
        pdf.finish_stream("/Root 1 0 R", &[], false, false);
        let result = Asset::from_source(Cursor::new(pdf.bytes));
        assert_eq!(result.is_ok(), count == 1_000_000);
    }
}

#[test]
fn compressed_integer_at_end_of_object_stream_can_resolve_length() {
    let mut pdf = metadata_pdf();
    let data = deflate(b"3 0 6");
    pdf.stream(
        6,
        &format!(
            "/Type /ObjStm /N 1 /First 4 /Length {} /Filter /FlateDecode",
            data.len()
        ),
        &data,
    );
    pdf.finish_stream("/Root 1 0 R", &[(3, 6, 0)], false, false);
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
}

/// A document whose XMP stream's length is in an object stream, with `extra` in
/// its cross-reference stream's dictionary.
fn object_stream_pdf(extra: &str) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.object(1, 0, b"<< /Type /Catalog /Metadata 2 0 R >>");
    pdf.stream(2, "/Type /Metadata /Subtype /XML /Length 3 0 R", b"<xmp/>");
    let data = deflate(b"3 0 6");
    pdf.stream(
        4,
        &format!(
            "/Type /ObjStm /N 1 /First 4 /Length {} /Filter /FlateDecode",
            data.len()
        ),
        &data,
    );
    pdf.finish_stream(&format!("/Root 1 0 R {extra}"), &[(3, 4, 0)], false, false);
    pdf.bytes
}

#[test]
fn consolidating_with_a_huge_size_lists_only_the_objects() {
    use asset_io::containers::pdf::PdfUpdates;
    // A size of four billion objects, of which five exist. The cross-reference
    // stream is last, so lengthening its dictionary moves no other object.
    let bytes = object_stream_pdf("/Index [0 6]");
    let at = bytes
        .windows(8)
        .position(|window| window == b"/Size 6 ")
        .unwrap();
    let bytes = [&bytes[..at], b"/Size 4000000000 ", &bytes[at + 8..]].concat();
    let source = asset_io::Asset::open(Cursor::new(&bytes), Some("pdf")).unwrap();
    let mut output = Vec::new();
    source
        .write(
            &mut output,
            &asset_io::Updates::new()
                .set_c2pa(asset_io::testing::c2pa_store(&[&[0x78; 64]]))
                .consolidate(),
            &mut asset_io::NullSink,
        )
        .unwrap();
    assert!(output.len() < bytes.len() + 1024);
    let consolidated = asset_io::Asset::open(Cursor::new(&output), Some("pdf")).unwrap();
    assert_eq!(
        consolidated.xmp().unwrap().as_deref(),
        Some(b"<xmp/>".as_slice())
    );
}

#[test]
fn consolidating_keeps_objects_in_object_streams() {
    use asset_io::containers::pdf::PdfUpdates;
    // The XMP stream's length is in an object stream, which a consolidated
    // document keeps, so it needs a cross-reference stream.
    let bytes = object_stream_pdf("");
    let source = asset_io::Asset::open(Cursor::new(&bytes), Some("pdf")).unwrap();
    let store = asset_io::testing::c2pa_store(&[&[0x77; 64]]);
    let mut output = Vec::new();
    let planned = source
        .write(
            &mut output,
            &asset_io::Updates::new()
                .set_c2pa(store.clone())
                .consolidate(),
            &mut asset_io::NullSink,
        )
        .unwrap();
    assert!(!output.windows(5).any(|window| window == b"\nxref"));
    assert_eq!(
        output.windows(11).filter(|w| *w == b"/Type /XRef").count(),
        1,
        "only the new cross-reference stream"
    );
    let consolidated = asset_io::Asset::open(Cursor::new(&output), Some("pdf")).unwrap();
    assert_eq!(
        consolidated.xmp().unwrap().as_deref(),
        Some(b"<xmp/>".as_slice())
    );
    assert_eq!(consolidated.c2pa_store().unwrap(), Some(store));
    assert_eq!(planned.segments(), consolidated.segments());
}

#[test]
fn no_metadata_is_not_an_error() {
    let mut asset = Asset::from_source(Cursor::new(document(b"<< /Type /Catalog >>", ""))).unwrap();
    assert!(asset.xmp().unwrap().is_none());
    assert!(asset.jumbf().unwrap().is_none());
}

#[test]
fn only_catalog_referenced_metadata_is_exposed() {
    let mut pdf = metadata_pdf();
    pdf.object(1, 0, b"<< /Type /Catalog >>");
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert!(asset.xmp().unwrap().is_none());
    assert!(asset.jumbf().unwrap().is_none());
}

#[test]
fn latest_revision_wins_and_inherits_trailer_root() {
    let mut pdf = metadata_pdf();
    let previous = pdf.finish("/Root 1 0 R");
    pdf.entries.clear();
    pdf.stream(2, "/Type /Metadata /Subtype /XML /Length 3", b"new");
    pdf.finish(&format!("/Prev {previous}"));
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"new".as_slice()));
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
}

#[test]
fn latest_catalog_can_remove_old_metadata() {
    let mut pdf = metadata_pdf();
    let previous = pdf.finish("/Root 1 0 R");
    pdf.entries.clear();
    pdf.object(1, 0, b"<< /Type /Catalog >>");
    pdf.finish(&format!("/Root 1 0 R /Prev {previous}"));
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert!(asset.xmp().unwrap().is_none());
    assert!(asset.jumbf().unwrap().is_none());
}

#[test]
fn free_entries_mask_older_objects() {
    let mut pdf = metadata_pdf();
    let previous = pdf.finish("/Root 1 0 R");
    pdf.entries.clear();
    pdf.entries.insert(2, (0, 1, false));
    pdf.finish(&format!("/Prev {previous}"));
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
}

#[test]
fn names_comments_strings_and_nested_values_are_lexed_not_scanned() {
    let catalog = b"<< /Type /Cat#61log % /Metadata 2 0 R\n /Ignored [(fake /Metadata 2 0 R) <2f4d65746164617461> << /AF null >> -3 0 1.5 0 .5 0 +1.5 0 -1.5 true] >>";
    let mut asset = Asset::from_source(Cursor::new(document(catalog, ""))).unwrap();
    assert!(asset.xmp().unwrap().is_none());
    assert!(asset.jumbf().unwrap().is_none());
}

#[test]
fn af_can_be_an_indirect_array_or_a_file_specification() {
    for af in ["6 0 R", "4 0 R"] {
        let mut pdf = metadata_pdf();
        pdf.object(1, 0, format!("<< /Type /Catalog /AF {af} >>").as_bytes());
        pdf.object(6, 0, b"[4 0 R]");
        pdf.finish("/Root 1 0 R");
        let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
        assert_eq!(
            asset.jumbf().unwrap().as_deref(),
            Some(b"manifest".as_slice())
        );
    }
}

#[test]
fn accepts_crlf_and_binary_payload_with_fake_keywords() {
    let payload = b"\0endstream\nendobj\nxref\n%%EOF\xff";
    let mut pdf = Pdf::new();
    pdf.object(1, 0, b"<< /Type /Catalog /Metadata 2 0 R >>");
    let mut body = format!(
        "<< /Type /Metadata /Subtype /XML /Length {} >>\r\nstream\r\n",
        payload.len()
    )
    .into_bytes();
    body.extend_from_slice(payload);
    body.extend_from_slice(b"\r\nendstream");
    pdf.object(2, 0, &body);
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes)).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(payload.as_slice()));
}

#[test]
fn rejects_unsupported_features_explicitly() {
    // Encryption by a handler other than the standard one, or with a password.
    for extra in [
        "/Encrypt << /Filter /Adobe.PubSec /V 4 /R 4 >> /ID [<00> <00>]",
        "/Encrypt << /Filter /Standard /V 3 /R 3 >> /ID [<00> <00>]",
    ] {
        assert!(matches!(
            parse_error(document(b"<< /Type /Catalog >>", extra)),
            Error::UnsupportedFeature(_)
        ));
    }
    // An encryption dictionary or cross-reference stream that is not there is malformed.
    for extra in ["/Encrypt 9 0 R", "/XRefStm 9"] {
        assert!(matches!(
            parse_error(document(b"<< /Type /Catalog >>", extra)),
            Error::InvalidFormat(_)
        ));
    }
    for extra in [
        "/Filter [/ASCII85Decode]",
        "/Filter [/FlateDecode /FlateDecode]",
        "/Filter [/FlateDecode /Crypt]",
        "/Filter [/Crypt /FlateDecode] /DecodeParms [null null]",
        "/F (remote.pdf)",
        "/Filter /FlateDecode /DecodeParms << /Predictor 2 >>",
    ] {
        let mut pdf = metadata_pdf();
        pdf.stream(
            2,
            &format!("/Type /Metadata /Subtype /XML /Length 6 {extra}"),
            b"<xmp/>",
        );
        pdf.finish("/Root 1 0 R");
        assert!(matches!(
            parse_error(pdf.bytes),
            Error::UnsupportedFeature(_)
        ));
    }
    let mut pdf = metadata_pdf();
    pdf.stream(
        2,
        "/Type /Metadata /Subtype /XML /Length 6 /Filter [/FlateDecode] /DecodeParms [null null]",
        b"<xmp/>",
    );
    pdf.finish("/Root 1 0 R");
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
    let bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /XRef >>\nendobj\nstartxref\n9\n%%EOF\n".to_vec();
    assert!(matches!(parse_error(bytes), Error::InvalidFormat(_)));
}

#[test]
fn rejects_malformed_or_ambiguous_catalogs() {
    for body in [
        "<< /Type /Catalog /Type /Catalog >>",
        "<< /Type /Pages >>",
        "<< /Type /Catalog /Metadata 99 0 R >>",
        "<< /Type /Catalog /Metadata 2 1 R >>",
        "<< /Type /Catalog /AF [4 0 R 4 0 R] >>",
        "<< /Type /Catalog /Metadata 1 0 R >>",
        "<< /Type /Catalog /AF 3 0 R >>",
    ] {
        let mut pdf = metadata_pdf();
        pdf.object(1, 0, body.as_bytes());
        pdf.finish("/Root 1 0 R");
        assert!(
            matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)),
            "{body}"
        );
    }
}

#[test]
fn rejects_bad_lengths_and_stream_terminators() {
    for length in [
        "-1",
        "1.5",
        "18446744073709551616",
        "18446744073709551615",
        "268435457",
        "999999",
        "2 0 R",
        "0",
        "8",
    ] {
        let mut pdf = metadata_pdf();
        pdf.stream(
            2,
            &format!("/Type /Metadata /Subtype /XML /Length {length}"),
            b"<xmp/>",
        );
        pdf.finish("/Root 1 0 R");
        assert!(
            matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)),
            "{length}"
        );
    }
    let mut pdf = metadata_pdf();
    pdf.object(
        2,
        0,
        b"<< /Type /Metadata /Subtype /XML /Length 6 >>\nstream\n<xmp/>\nendobj",
    );
    pdf.finish("/Root 1 0 R");
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
}

#[test]
fn rejects_cycles_and_deep_syntax() {
    let mut pdf = Pdf::new();
    pdf.object(1, 0, b"2 0 R");
    pdf.object(2, 0, b"1 0 R");
    pdf.finish("/Root 1 0 R");
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
    let body = format!(
        "<< /Type /Catalog /Ignored {}0{} >>",
        "[".repeat(33),
        "]".repeat(33)
    );
    assert!(matches!(
        parse_error(document(body.as_bytes(), "")),
        Error::InvalidFormat(_)
    ));
    assert!(matches!(
        parse_error(document(
            b"<< /Type /Catalog >>",
            "/Prev 18446744073709551615"
        )),
        Error::InvalidFormat(_)
    ));
}

#[test]
fn rejects_oversized_xrefs_and_tokens() {
    let bytes = b"%PDF-1.7\nxref\n0 100001\nstartxref\n9\n%%EOF\n".to_vec();
    assert!(matches!(parse_error(bytes), Error::InvalidFormat(_)));
    let body = format!("<< /Type /Catalog /{} 0 >>", "A".repeat(4097));
    assert!(matches!(
        parse_error(document(body.as_bytes(), "")),
        Error::InvalidFormat(_)
    ));
}

#[test]
fn accepts_committed_fuzz_seed() {
    let mut asset = Asset::from_source(Cursor::new(
        include_bytes!("fixtures/pdf_metadata.pdf").as_slice(),
    ))
    .unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));
    assert_eq!(
        asset.jumbf().unwrap().as_deref(),
        Some(b"manifest".as_slice())
    );
}

#[test]
fn rejects_conflicting_embedded_files() {
    let mut pdf = metadata_pdf();
    pdf.object(4, 0, b"<< /Subtype /application#2Fc2pa /AFRelationship /C2PA_Manifest /EF << /F 5 0 R /UF 2 0 R >> >>");
    pdf.finish("/Root 1 0 R");
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
}

#[test]
fn exact_metadata_size_limit_is_enforced_without_payload_allocation() {
    use std::io::Write;
    for length in [256u64 * 1024 * 1024, 256 * 1024 * 1024 + 1] {
        let mut prefix =
            b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog /Metadata 2 0 R >>\nendobj\n".to_vec();
        let metadata_offset = prefix.len();
        prefix.extend_from_slice(
            format!("2 0 obj\n<< /Type /Metadata /Subtype /XML /Length {length} >>\nstream\n")
                .as_bytes(),
        );
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&prefix).unwrap();
        file.seek(SeekFrom::Current(length as i64)).unwrap();
        file.write_all(b"\nendstream\nendobj\n").unwrap();
        let xref = file.stream_position().unwrap();
        write!(file, "xref\n0 3\n0000000000 65535 f \n0000000009 00000 n \n{metadata_offset:010} 00000 n \ntrailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").unwrap();
        let asset = Asset::from_file(file);
        if length == 256 * 1024 * 1024 {
            let asset = asset.unwrap();
            let segment = asset
                .structure()
                .segments()
                .iter()
                .find(|s| s.kind() == SegmentKind::Metadata)
                .unwrap();
            assert_eq!(segment.location().size, length);
        } else {
            assert!(matches!(asset, Err(Error::InvalidFormat(_))));
        }
    }
}

#[test]
fn exact_revision_limit_is_enforced() {
    for revisions in [128, 129] {
        let mut pdf = Pdf::new();
        pdf.object(1, 0, b"<< /Type /Catalog >>");
        let mut previous = pdf.finish("/Root 1 0 R");
        pdf.entries.clear();
        for _ in 1..revisions {
            previous = pdf.finish(&format!("/Prev {previous}"));
        }
        let result = Asset::from_source(Cursor::new(pdf.bytes));
        assert_eq!(result.is_ok(), revisions == 128);
    }
}

#[test]
fn exact_object_resolution_limit_is_enforced() {
    for references in [4095, 4096] {
        let mut pdf = Pdf::new();
        let body = format!("<< /Type /Catalog /AF [{}] >>", "2 0 R ".repeat(references));
        pdf.object(1, 0, body.as_bytes());
        pdf.object(2, 0, b"<< /AFRelationship /Data >>");
        pdf.finish("/Root 1 0 R");
        let result = Asset::from_source(Cursor::new(pdf.bytes));
        assert_eq!(result.is_ok(), references == 4095);
    }
}

#[test]
fn exact_indirect_reference_depth_is_enforced() {
    for depth in [32, 33] {
        let mut pdf = Pdf::new();
        for id in 1..depth {
            pdf.object(id, 0, format!("{} 0 R", id + 1).as_bytes());
        }
        pdf.object(depth, 0, b"<< /Type /Catalog >>");
        pdf.finish("/Root 1 0 R");
        let result = Asset::from_source(Cursor::new(pdf.bytes));
        assert_eq!(result.is_ok(), depth == 32);
    }
}

#[test]
fn syntax_work_limit_includes_ignored_strings_and_comments() {
    for ignored in [
        format!("({})", "x".repeat(16 * 1024 * 1024)),
        format!("%{}\nnull", "x".repeat(16 * 1024 * 1024)),
    ] {
        let body = format!("<< /Type /Catalog /Ignored {ignored} >>");
        let error = parse_error(document(body.as_bytes(), ""));
        assert!(error.to_string().contains("syntax work limit"), "{error}");
    }
}

#[test]
fn exact_xref_entry_limit_is_enforced() {
    for count in [100_000, 100_001] {
        let mut bytes = b"%PDF-1.7\n1 0 obj\n<< /Type /Catalog >>\nendobj\n".to_vec();
        let xref = bytes.len();
        bytes.extend_from_slice(
            format!("xref\n0 {count}\n0000000000 65535 f\n0000000009 00000 n\n").as_bytes(),
        );
        for _ in 2..count {
            bytes.extend_from_slice(b"0000000000 00000 f\n");
        }

        bytes.extend_from_slice(
            format!("trailer\n<< /Size {count} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n")
                .as_bytes(),
        );
        let result = Asset::from_source(Cursor::new(bytes));
        assert_eq!(result.is_ok(), count == 100_000);
    }
}

#[test]
fn exact_syntax_node_limit_is_enforced() {
    for count in [99_990, 99_991] {
        let body = format!("<< /Type /Catalog /Ignored [{}] >>", "null ".repeat(count));
        let result = Asset::from_source(Cursor::new(document(body.as_bytes(), "")));
        assert_eq!(result.is_ok(), count == 99_990);
    }
}

#[test]
fn exact_name_and_nesting_limits_are_enforced() {
    for count in [4096, 4097] {
        let body = format!("<< /Type /Catalog /{} null >>", "x".repeat(count));
        let result = Asset::from_source(Cursor::new(document(body.as_bytes(), "")));
        assert_eq!(result.is_ok(), count == 4096);
    }
    for count in [30, 31] {
        let body = format!(
            "<< /Type /Catalog /Ignored {}null{} >>",
            "[".repeat(count),
            "]".repeat(count)
        );
        let result = Asset::from_source(Cursor::new(document(body.as_bytes(), "")));
        assert_eq!(result.is_ok(), count == 30);
    }
}

#[cfg(feature = "memory-mapped")]
#[test]
fn mmap_exposes_borrowed_metadata_bytes() {
    let mut pdf = metadata_pdf();
    pdf.finish("/Root 1 0 R");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("metadata.pdf");
    std::fs::write(&path, &pdf.bytes).unwrap();
    // This test owns the file and does not modify it while mapped.
    let file = std::fs::File::open(&path).unwrap();
    let mapped = unsafe { asset_io::MappedFile::map(&file) }.unwrap();
    let structure = mapped
        .parse(
            &HandlerRegistry::new().with_handler(asset_io::containers::pdf::PdfHandler),
            None,
        )
        .unwrap();
    let xmp = structure.require_item(ItemKind::Xmp).unwrap();
    assert_eq!(
        &*structure.slice_item(mapped.as_bytes(), xmp).unwrap(),
        b"<xmp/>"
    );
}

#[test]
fn io_errors_are_propagated() {
    struct Broken(Cursor<Vec<u8>>);
    impl Read for Broken {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            if self.0.position() > 16 {
                return Err(std::io::Error::other("injected read failure"));
            }
            self.0.read(bytes)
        }
    }
    impl Seek for Broken {
        fn seek(&mut self, position: SeekFrom) -> std::io::Result<u64> {
            self.0.seek(position)
        }
    }
    let mut pdf = metadata_pdf();
    pdf.finish("/Root 1 0 R");
    assert!(matches!(
        Asset::from_source(Broken(Cursor::new(pdf.bytes))),
        Err(Error::Io(_))
    ));
}

#[test]
fn rejects_xref_object_identity_mismatch() {
    let mut pdf = metadata_pdf();
    let offset = pdf.entries[&2].0;
    pdf.bytes[offset as usize] = b'9';
    pdf.finish("/Root 1 0 R");
    assert!(matches!(parse_error(pdf.bytes), Error::InvalidFormat(_)));
}

#[test]
fn rejects_truncation_and_trailing_garbage_without_panicking() {
    let mut pdf = metadata_pdf();
    pdf.finish("/Root 1 0 R");
    for end in 0..pdf.bytes.len() - 1 {
        assert!(
            Asset::from_source(Cursor::new(&pdf.bytes[..end])).is_err(),
            "truncation at {end}"
        );
    }
    pdf.bytes.extend_from_slice(b"garbage");
    assert!(Asset::from_source(Cursor::new(pdf.bytes)).is_err());
}

#[test]
fn parse_io_is_bounded_independently_of_payload_size() {
    for length in [1024 * 1024, 8 * 1024 * 1024] {
        let mut pdf = Pdf::new();
        pdf.object(1, 0, b"<< /Type /Catalog /Metadata 2 0 R >>");
        pdf.stream(
            2,
            &format!("/Type /Metadata /Subtype /XML /Length {length}"),
            &vec![b'x'; length],
        );
        pdf.finish("/Root 1 0 R");
        let read = std::rc::Rc::new(std::cell::Cell::new(0));
        let mut asset = Asset::from_source(Counted {
            source: Cursor::new(pdf.bytes),
            read: read.clone(),
        })
        .unwrap();
        assert!(
            read.get() < 64 * 1024,
            "parse read {} bytes for {length}-byte payload",
            read.get()
        );
        assert_eq!(asset.xmp().unwrap().unwrap().len(), length);
    }
}

#[test]
fn sparse_gigabyte_pdf_retrieves_compressed_xmp_with_bounded_io() {
    use std::io::Write;
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(b"%PDF-1.7\n").unwrap();
    file.seek(SeekFrom::Start(1024 * 1024 * 1024)).unwrap();
    let catalog = file.stream_position().unwrap();
    file.write_all(b"1 0 obj\n<< /Type /Catalog /Metadata 2 0 R >>\nendobj\n")
        .unwrap();
    let metadata = file.stream_position().unwrap();
    let encoded = deflate(b"<large-document-xmp/>");
    write!(
        file,
        "2 0 obj\n<< /Type /Metadata /Subtype /XML /Filter /FlateDecode /Length {} >>\nstream\n",
        encoded.len()
    )
    .unwrap();
    file.write_all(&encoded).unwrap();
    file.write_all(b"\nendstream\nendobj\n").unwrap();
    let xref = file.stream_position().unwrap();
    let mut rows = Vec::new();
    for offset in [catalog, metadata, xref] {
        rows.push(1);
        rows.extend_from_slice(&(offset as u32).to_be_bytes());
        rows.extend_from_slice(&[0, 0]);
    }
    let encoded = deflate(&rows);
    write!(file, "3 0 obj\n<< /Type /XRef /Size 4 /Index [1 3] /W [1 4 2] /Root 1 0 R /Filter /FlateDecode /Length {} >>\nstream\n", encoded.len()).unwrap();
    file.write_all(&encoded).unwrap();
    write!(file, "\nendstream\nendobj\nstartxref\n{xref}\n%%EOF\n").unwrap();
    let read = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut asset = Asset::from_source(Counted {
        source: file,
        read: read.clone(),
    })
    .unwrap();
    assert_eq!(
        asset.xmp().unwrap().as_deref(),
        Some(b"<large-document-xmp/>".as_slice())
    );
    assert!(asset.jumbf().unwrap().is_none());
    assert!(asset.structure().total_size() > 1024 * 1024 * 1024);
    assert!(read.get() < 64 * 1024, "read {} bytes", read.get());
}

#[test]
fn a_sink_that_skips_the_store_sees_exactly_the_rest() {
    use asset_io::{Chunk, Role, Sink};

    /// Wants everything but the payload of the segment holding the C2PA store.
    struct SkipStore(Vec<u8>, asset_io::ByteRange);
    impl Sink for SkipStore {
        fn wants(&self, segment: &Segment, role: Role) -> bool {
            !(segment.range().contains(&self.1) && role == Role::Payload)
        }

        fn chunk(&mut self, chunk: Chunk<'_>) -> asset_io::Result<()> {
            self.0.extend_from_slice(chunk.data);
            Ok(())
        }
    }

    let mut pdf = metadata_pdf();
    pdf.finish("/Root 1 0 R");
    let mut asset = Asset::from_source(Cursor::new(pdf.bytes.clone())).unwrap();
    let store = asset
        .structure()
        .require_item(ItemKind::C2pa)
        .unwrap()
        .extents()
        .next()
        .unwrap()
        .range();
    let (offset, end) = (store.offset() as usize, store.end() as usize);
    let mut expected = pdf.bytes[..offset].to_vec();
    expected.extend_from_slice(&pdf.bytes[end..]);

    let mut sink = SkipStore(Vec::new(), store);
    asset.structure.read(&mut asset.source, &mut sink).unwrap();
    assert_eq!(sink.0, expected);
}

/// A hybrid-reference file: the catalog is in an object stream that only the
/// `XRefStm` cross-reference stream lists. The classic table marks it free, as
/// hybrid files do so that older readers pass it over.
fn hybrid_pdf(stream_rows: &[u8], index: &str, xref_stm: bool) -> Vec<u8> {
    let mut pdf = Pdf::new();
    pdf.stream(2, "/Type /Metadata /Subtype /XML /Length 6", b"<xmp/>");
    let header = b"1 0 ";
    let mut objects = header.to_vec();
    objects.extend_from_slice(b"<< /Type /Catalog /Metadata 2 0 R >>");
    pdf.stream(
        3,
        &format!(
            "/Type /ObjStm /N 1 /First {} /Length {}",
            header.len(),
            objects.len()
        ),
        &objects,
    );
    let offset = pdf.bytes.len();
    pdf.stream(
        4,
        &format!(
            "/Type /XRef /Size 5 /W [1 4 2] /Index [{index}] /Length {}",
            stream_rows.len()
        ),
        stream_rows,
    );
    pdf.entries.insert(1, (0, 0, false));
    let extra = if xref_stm {
        format!("/Root 1 0 R /XRefStm {offset}")
    } else {
        "/Root 1 0 R".to_string()
    };
    pdf.finish(&extra);
    pdf.bytes
}

#[test]
fn hybrid_reference_files_find_objects_only_their_stream_lists() {
    // Object 1 is at index 0 of object stream 3.
    let catalog = [2, 0, 0, 0, 3, 0, 0];
    let bytes = hybrid_pdf(&catalog, "1 1", true);
    let mut asset = Asset::from_source(Cursor::new(bytes.clone())).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));

    // Without the stream, the catalog is a free object.
    assert!(matches!(
        parse_error(hybrid_pdf(&catalog, "1 1", false)),
        Error::InvalidFormat(_)
    ));

    // An object the table has in use is found there, whatever the stream says.
    let mut rows = catalog.to_vec();
    rows.extend_from_slice(&[2, 0, 0, 0, 3, 0, 9]);
    let mut asset = Asset::from_source(Cursor::new(hybrid_pdf(&rows, "1 2", true))).unwrap();
    assert_eq!(asset.xmp().unwrap().as_deref(), Some(b"<xmp/>".as_slice()));

    // An appended revision reads back, and its trailer does not claim the stream.
    let source = asset_io::Asset::open(Cursor::new(&bytes), Some("pdf")).unwrap();
    let mut output = Vec::new();
    source
        .write(
            &mut output,
            &asset_io::Updates::new().set_xmp(b"<new/>".to_vec()),
            &mut asset_io::NullSink,
        )
        .unwrap();
    assert!(!output[bytes.len()..]
        .windows(8)
        .any(|window| window == b"/XRefStm"));
    let written = asset_io::Asset::open(Cursor::new(&output), Some("pdf")).unwrap();
    assert_eq!(
        written.xmp().unwrap().as_deref(),
        Some(b"<new/>".as_slice())
    );

    // Consolidated, the catalog is rewritten as an ordinary object, so a classic
    // table lists everything, and no section is hybrid.
    use asset_io::containers::pdf::PdfUpdates;
    let store = asset_io::testing::c2pa_store(&[&[0x66; 64]]);
    let mut output = Vec::new();
    source
        .write(
            &mut output,
            &asset_io::Updates::new()
                .set_c2pa(store.clone())
                .consolidate(),
            &mut asset_io::NullSink,
        )
        .unwrap();
    assert!(!output.windows(8).any(|window| window == b"/XRefStm"));
    let consolidated = asset_io::Asset::open(Cursor::new(&output), Some("pdf")).unwrap();
    assert_eq!(
        consolidated.xmp().unwrap().as_deref(),
        Some(b"<xmp/>".as_slice())
    );
    assert_eq!(consolidated.c2pa_store().unwrap(), Some(store));
}

// The encrypted fixtures are made by pypdf (tests/fixtures/make_pdf_encrypted.py).
const ENCRYPTED_XMP: &[u8] = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF/></x:xmpmeta>";
const ENCRYPTED_STORE: &[u8] = b"placeholder C2PA store for encrypted PDF tests";

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!(
        "{}/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap()
}

/// The encrypted fixtures that open without a password: their crypt method, and
/// whether they have crypt filters (encryption version 4 and later), which a
/// C2PA store needs.
const OPENABLE: [(&str, &str, bool); 7] = [
    ("pdf_rc4_40.pdf", "RC4", false),
    ("pdf_rc4_128.pdf", "RC4", false),
    ("pdf_aes_128.pdf", "AESV2", true),
    ("pdf_aes_256.pdf", "AESV3", true),
    ("pdf_aes_256_r5.pdf", "AESV3", true),
    // These open with an empty owner password, not the user password.
    ("pdf_rc4_owner.pdf", "RC4", false),
    ("pdf_aes_256_owner.pdf", "AESV3", true),
];

#[test]
fn encrypted_pdfs_that_open_without_a_password_are_read() {
    for (name, method, _) in OPENABLE {
        let bytes = fixture(name);
        let asset = asset_io::Asset::open(Cursor::new(bytes.clone()), Some("pdf")).unwrap();
        assert_eq!(
            asset.xmp().unwrap().as_deref(),
            Some(ENCRYPTED_XMP),
            "{name}"
        );
        assert_eq!(
            asset.c2pa_store().unwrap().as_deref(),
            Some(ENCRYPTED_STORE),
            "{name}"
        );
        // The stored bytes are the encrypted ones, which a hash covers; the item
        // says how they are encrypted.
        let item = asset.c2pa_item().unwrap().unwrap();
        assert_eq!(
            item.transfer(),
            &TransferEncoding::unknown(method).unwrap(),
            "{name}"
        );
        assert_ne!(asset.read_item(item).unwrap(), ENCRYPTED_STORE, "{name}");
        assert!(matches!(
            asset.patch(item, ENCRYPTED_STORE),
            Err(Error::UnsupportedFeature(_))
        ));
        let mut copy = Vec::new();
        asset
            .write(
                &mut copy,
                &asset_io::Updates::new(),
                &mut asset_io::NullSink,
            )
            .unwrap();
        assert_eq!(copy, bytes, "{name}");
    }
}

#[test]
fn encrypted_pdfs_take_encrypted_xmp_revisions() {
    let xmp = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><new/></x:xmpmeta>".to_vec();
    for (name, method, _) in OPENABLE {
        let source = asset_io::Asset::open(Cursor::new(fixture(name)), Some("pdf")).unwrap();
        let mut output = Vec::new();
        let written = source
            .write(
                &mut output,
                &asset_io::Updates::new().set_xmp(xmp.clone()),
                &mut asset_io::NullSink,
            )
            .unwrap();
        // The new stream is encrypted like the rest of the document.
        let output = asset_io::Asset::from_parts(written, Cursor::new(output));
        let item = output.require_item(ItemKind::Xmp).unwrap();
        assert_eq!(item.transfer(), &TransferEncoding::unknown(method).unwrap());
        assert_ne!(output.read_item(item).unwrap(), xmp, "{name}");
        // The structure the write returned reads it, as a fresh parse does.
        assert_eq!(
            output.xmp().unwrap().as_deref(),
            Some(xmp.as_slice()),
            "{name}"
        );
        let reparsed =
            asset_io::Asset::open(Cursor::new(output.into_source().into_inner()), Some("pdf"))
                .unwrap();
        assert_eq!(
            reparsed.xmp().unwrap().as_deref(),
            Some(xmp.as_slice()),
            "{name}"
        );
        assert_eq!(
            reparsed.c2pa_store().unwrap().as_deref(),
            Some(ENCRYPTED_STORE),
            "{name}"
        );

        // Empty XMP is an empty stream, unencrypted, as in any document.
        let mut output = Vec::new();
        let written = source
            .write(
                &mut output,
                &asset_io::Updates::new().set_xmp(Vec::new()),
                &mut asset_io::NullSink,
            )
            .unwrap();
        assert_eq!(written.total_size(), output.len() as u64, "{name}");
        let reparsed = asset_io::Asset::open(Cursor::new(output), Some("pdf")).unwrap();
        assert_eq!(reparsed.xmp().unwrap(), None, "{name}");
        assert_eq!(
            reparsed.c2pa_store().unwrap().as_deref(),
            Some(ENCRYPTED_STORE),
            "{name}"
        );
    }
}

#[test]
fn encrypted_pdfs_take_unencrypted_c2pa_stores_where_crypt_filters_allow() {
    let placeholder = asset_io::testing::c2pa_store(&[&[0; 64]]);
    let signed = asset_io::testing::c2pa_store(&[&[7; 64]]);
    for (name, _, crypt_filters) in OPENABLE {
        let source = asset_io::Asset::open(Cursor::new(fixture(name)), Some("pdf")).unwrap();
        let updates = asset_io::Updates::new().set_c2pa(placeholder.clone());
        let mut output = Vec::new();
        let written = source.write(&mut output, &updates, &mut asset_io::NullSink);
        if !crypt_filters {
            // C2PA 2.5 (A.4.1) requires an Identity crypt filter, which these lack.
            assert!(
                matches!(written, Err(Error::UnsupportedFeature(_))),
                "{name}"
            );
            continue;
        }
        // The store is not encrypted, so its placeholder can be filled in place.
        let output = asset_io::Asset::from_parts(written.unwrap(), Cursor::new(output));
        let item = output.c2pa_item().unwrap().unwrap();
        assert_eq!(item.transfer(), &TransferEncoding::Identity, "{name}");
        assert_eq!(output.read_item(item).unwrap(), placeholder, "{name}");
        output.patch_c2pa_store(&signed).unwrap();
        let patched =
            asset_io::Asset::open(Cursor::new(output.into_source().into_inner()), Some("pdf"))
                .unwrap();
        assert_eq!(
            patched.c2pa_store().unwrap(),
            Some(signed.clone()),
            "{name}"
        );
        assert_eq!(
            patched.xmp().unwrap().as_deref(),
            Some(ENCRYPTED_XMP),
            "{name}"
        );
    }
}

#[test]
fn encrypted_pdfs_that_need_a_password_are_unsupported() {
    let error = asset_io::Asset::open(
        Cursor::new(fixture("unsupported/pdf_password.pdf")),
        Some("pdf"),
    )
    .map(|_| ())
    .unwrap_err();
    assert!(
        matches!(&error, Error::UnsupportedFeature(reason) if reason.contains("password")),
        "{error}"
    );
}
