/*
 * Copyright 2026 Adobe. All rights reserved.
 * This file is licensed to you under the Apache License,
 * Version 2.0 (http://www.apache.org/licenses/LICENSE-2.0)
 * or the MIT license (http://opensource.org/licenses/MIT),
 * at your option.
 *
 * Unless required by applicable law or agreed to in writing,
 * this software is distributed on an "AS IS" BASIS, WITHOUT
 * WARRANTIES OR REPRESENTATIONS OF ANY KIND, either express or
 * implied. See the LICENSE-MIT and LICENSE-APACHE files for the
 * specific language governing permissions and limitations under
 * each license.
 */

#include "asset_io.h"
#include <assert.h>
#include <string.h>

static const unsigned char jpeg[] = {0xff, 0xd8, 0xff, 0xd9};

int main(void) {
    assert(asset_io_abi_version() == 1);
    AssetIoRegistry *registry = asset_io_registry_new(1);
    assert(registry);
    AssetIoAsset *asset = asset_io_parse_memory(registry, "jpg", jpeg, sizeof jpeg);
    assert(asset);
    AssetIoUpdates *updates = asset_io_updates_new();
    const unsigned char xmp[] = "<x:xmpmeta/>";
    assert(asset_io_updates_metadata(updates, 1, 1, xmp, sizeof xmp - 1) == 0);
    AssetIoBuffer *output = asset_io_write_memory(asset, updates);
    assert(output);
    size_t len = 0;
    const unsigned char *bytes = asset_io_buffer_data(output, &len);
    assert(bytes && len > sizeof jpeg);
    AssetIoAsset *reparsed = asset_io_parse_memory(registry, NULL, bytes, len);
    assert(reparsed);
    AssetIoBuffer *metadata = asset_io_metadata_bytes(reparsed, 1);
    assert(metadata);
    bytes = asset_io_buffer_data(metadata, &len);
    assert(len == sizeof xmp - 1 && memcmp(bytes, xmp, len) == 0);
    AssetIoStructure *structure = asset_io_asset_structure(reparsed);
    AssetIoBuffer *json = asset_io_structure_json(structure);
    assert(json);

    /* Caller-driven parse: the library asks for bytes; this loop supplies them. */
    AssetIoOp *op = asset_io_op_parse(registry, NULL, sizeof jpeg);
    assert(op);
    int event;
    while ((event = asset_io_op_step(op)) == ASSET_IO_EVENT_READ) {
        uint64_t offset = 0;
        size_t max = 0;
        assert(asset_io_op_read_request(op, &offset, NULL, &max) == 0);
        size_t capacity = 0;
        uint8_t *buf = asset_io_op_read_buffer(op, &capacity);
        assert(buf && capacity == max);
        size_t n = offset < sizeof jpeg ? sizeof jpeg - (size_t)offset : 0;
        n = n < max ? n : max;
        memcpy(buf, jpeg + offset, n);
        assert(asset_io_op_read_commit(op, n) == 0);
    }
    assert(event == ASSET_IO_EVENT_DONE);
    AssetIoStructure *parsed = asset_io_op_take_structure(op);
    assert(parsed);
    assert(asset_io_free(parsed) == 0);
    assert(asset_io_free(op) == 0);

    assert(asset_io_free(json) == 0);
    assert(asset_io_free(structure) == 0);
    assert(asset_io_free(metadata) == 0);
    assert(asset_io_free(reparsed) == 0);
    assert(asset_io_free(output) == 0);
    assert(asset_io_free(updates) == 0);
    assert(asset_io_free(asset) == 0);
    assert(asset_io_free(registry) == 0);
    assert(asset_io_free(NULL) == 0);
    return 0;
}
