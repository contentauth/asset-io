# Copyright 2026 Adobe. All rights reserved.
# This file is licensed to you under the Apache License,
# Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
# or the MIT license (http://opensource.org/licenses/MIT),
# at your option.

"""Generate the encrypted PDF fixtures with pypdf, an independent encryptor.

    python3 -m venv venv && venv/bin/pip install pypdf cryptography
    venv/bin/python tests/fixtures/make_pdf_encrypted.py

Each file has one blank page, an XMP metadata stream and a document-level C2PA
store, encrypted with the standard security handler. The store is a placeholder,
not a valid manifest. Output is not byte-for-byte reproducible: pypdf draws a
random document ID and AES initialization vectors.
"""

import os

from pypdf import PdfWriter
from pypdf._encryption import Encryption
from pypdf.generic import (
    ArrayObject,
    DecodedStreamObject,
    DictionaryObject,
    NameObject,
    NumberObject,
    TextStringObject,
)

HERE = os.path.dirname(os.path.abspath(__file__))
XMP = b'<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF/></x:xmpmeta>'
STORE = b"placeholder C2PA store for encrypted PDF tests"

# pypdf replaces an empty owner password with the user password, so an empty
# owner password is passed as this sentinel and encoded as empty.
EMPTY_OWNER = "<empty owner password>"
_encode_password = Encryption._encode_password


def _encode(self, password, *, strict=False):
    if password == EMPTY_OWNER:
        return b""
    return _encode_password(self, password, strict=strict)


Encryption._encode_password = _encode

# (file, algorithm, user password, owner password, compress XMP)
FIXTURES = [
    ("pdf_rc4_40.pdf", "RC4-40", "", "owner", False),
    ("pdf_rc4_128.pdf", "RC4-128", "", "owner", True),
    ("pdf_aes_128.pdf", "AES-128", "", "owner", True),
    ("pdf_aes_256.pdf", "AES-256", "", "owner", False),
    ("pdf_aes_256_r5.pdf", "AES-256-R5", "", "owner", True),
    # Opens with an empty owner password; the user password is not empty.
    ("pdf_rc4_owner.pdf", "RC4-128", "user", EMPTY_OWNER, False),
    ("pdf_aes_256_owner.pdf", "AES-256", "user", EMPTY_OWNER, False),
    # Needs a password either way. Kept apart, since it is not meant to parse.
    ("unsupported/pdf_password.pdf", "AES-128", "user", "owner", False),
]


def build(path, algorithm, user, owner, compress):
    writer = PdfWriter()
    writer.add_blank_page(72, 72)
    root = writer._root_object

    xmp = DecodedStreamObject()
    xmp.set_data(XMP)
    xmp[NameObject("/Type")] = NameObject("/Metadata")
    xmp[NameObject("/Subtype")] = NameObject("/XML")
    if compress:
        xmp = xmp.flate_encode()
    root[NameObject("/Metadata")] = writer._add_object(xmp)

    store = DecodedStreamObject()
    store.set_data(STORE)
    store[NameObject("/Type")] = NameObject("/EmbeddedFile")
    store[NameObject("/Subtype")] = NameObject("/application#2Fc2pa")
    spec = DictionaryObject(
        {
            NameObject("/Type"): NameObject("/Filespec"),
            NameObject("/F"): TextStringObject("manifest.c2pa"),
            NameObject("/UF"): TextStringObject("manifest.c2pa"),
            NameObject("/AFRelationship"): NameObject("/C2PA_Manifest"),
            NameObject("/EF"): DictionaryObject(
                {NameObject("/F"): writer._add_object(store)}
            ),
        }
    )
    spec_ref = writer._add_object(spec)
    root[NameObject("/AF")] = ArrayObject([spec_ref])
    tree = DictionaryObject(
        {NameObject("/Names"): ArrayObject([TextStringObject("Content Credentials"), spec_ref])}
    )
    root[NameObject("/Names")] = DictionaryObject(
        {NameObject("/EmbeddedFiles"): writer._add_object(tree)}
    )

    writer.encrypt(user_password=user, owner_password=owner, algorithm=algorithm)
    with open(path, "wb") as f:
        writer.write(f)
    print(path, os.path.getsize(path), "bytes")


for name, algorithm, user, owner, compress in FIXTURES:
    build(os.path.join(HERE, name), algorithm, user, owner, compress)
