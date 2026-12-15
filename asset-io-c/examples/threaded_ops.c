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

/*
 * Caller-driven operations with I/O on another thread.
 *
 *   threaded_ops FILE OUT [FORMAT]
 *
 * The main thread steps the operations; a worker thread does every pread and
 * pwrite, and supplies or consumes the bytes. The library never does I/O,
 * never calls back, and is never used by two threads at once. It parses FILE
 * and writes a copy to OUT with new XMP, then checks both against the
 * blocking API, and the XMP in OUT.
 */

#define _POSIX_C_SOURCE 200809L
#include "asset_io.h"
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <unistd.h>

static const char XMP[] = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>";

typedef struct {
    pthread_mutex_t mutex;
    pthread_cond_t changed;
    pthread_t driver;
    int src;
    int out;
    AssetIoOp *op;
    int job; /* the event the worker must service, or 0 */
    int stop;
    size_t jobs;
} Worker;

static void fail(const char *what) {
    fprintf(stderr, "%s", what);
    AssetIoBuffer *error = asset_io_last_error();
    if (error) {
        size_t len = 0;
        const uint8_t *bytes = asset_io_buffer_data(error, &len);
        fprintf(stderr, ": %.*s", (int)len, (const char *)bytes);
        asset_io_free(error);
    }
    fputc('\n', stderr);
    exit(1);
}

static void check(int error) {
    if (error != 0) {
        fprintf(stderr, "pthread: %s\n", strerror(error));
        exit(1);
    }
}

/* Read up to len bytes at offset, retrying short reads; returns -errno on error. */
static ssize_t read_at(int fd, uint8_t *buf, size_t len, uint64_t offset) {
    size_t done = 0;
    while (done < len) {
        if (offset + done > INT64_MAX)
            return -EOVERFLOW;
        ssize_t n = pread(fd, buf + done, len - done, (off_t)(offset + done));
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0)
            return -errno;
        if (n == 0)
            break;
        done += (size_t)n;
    }
    return (ssize_t)done;
}

static int write_at(int fd, const uint8_t *data, size_t len, uint64_t offset) {
    size_t done = 0;
    while (done < len) {
        if (offset + done > INT64_MAX)
            return EOVERFLOW;
        ssize_t n = pwrite(fd, data + done, len - done, (off_t)(offset + done));
        if (n < 0 && errno == EINTR)
            continue;
        if (n < 0)
            return errno;
        done += (size_t)n;
    }
    return 0;
}

/* Service one READ or WRITE event. A host error ends the operation with it. */
static void service(Worker *w, AssetIoOp *op, int job) {
    int error = 0;
    if (job == ASSET_IO_EVENT_READ) {
        uint64_t offset = 0;
        size_t max = 0, capacity = 0;
        if (asset_io_op_read_request(op, &offset, NULL, &max) != 0)
            fail("read request");
        uint8_t *buf = asset_io_op_read_buffer(op, &capacity);
        if (!buf || capacity != max)
            fail("read buffer");
        ssize_t n = read_at(w->src, buf, max, offset);
        if (n < 0)
            error = (int)-n;
        else if (asset_io_op_read_commit(op, (size_t)n) != 0)
            fail("read commit");
    } else {
        size_t len = 0;
        uint64_t offset = 0;
        const uint8_t *data = asset_io_op_write_data(op, &len, &offset, NULL, NULL);
        if (!data)
            fail("write data");
        error = write_at(w->out, data, len, offset);
    }
    if (error && asset_io_op_fail(op, strerror(error)) != 0)
        fail("report host failure");
}

static void *worker(void *context) {
    Worker *w = (Worker *)context;
    if (pthread_equal(pthread_self(), w->driver)) {
        fprintf(stderr, "the worker must not be the driving thread\n");
        exit(1);
    }
    check(pthread_mutex_lock(&w->mutex));
    for (;;) {
        while (!w->job && !w->stop)
            check(pthread_cond_wait(&w->changed, &w->mutex));
        if (w->stop)
            break;
        AssetIoOp *op = w->op;
        int job = w->job;
        check(pthread_mutex_unlock(&w->mutex));
        service(w, op, job);
        check(pthread_mutex_lock(&w->mutex));
        w->job = 0;
        w->jobs++;
        check(pthread_cond_broadcast(&w->changed));
    }
    check(pthread_mutex_unlock(&w->mutex));
    return NULL;
}

/* Step `op` to completion, handing each READ and WRITE to the worker. */
static void drive(Worker *w, AssetIoOp *op, const char *what) {
    for (;;) {
        int event = asset_io_op_step(op);
        if (event == ASSET_IO_EVENT_DONE)
            return;
        if (event == ASSET_IO_EVENT_YIELD)
            continue;
        if (event != ASSET_IO_EVENT_READ && event != ASSET_IO_EVENT_WRITE)
            fail(what);
        check(pthread_mutex_lock(&w->mutex));
        w->op = op;
        w->job = event;
        check(pthread_cond_broadcast(&w->changed));
        while (w->job)
            check(pthread_cond_wait(&w->changed, &w->mutex));
        check(pthread_mutex_unlock(&w->mutex));
    }
}

static uint8_t *read_all(int fd, size_t *len) {
    struct stat st;
    if (fstat(fd, &st) != 0 || st.st_size < 0)
        return NULL;
    *len = (size_t)st.st_size;
    uint8_t *bytes = (uint8_t *)malloc(*len ? *len : 1);
    if (bytes && read_at(fd, bytes, *len, 0) != (ssize_t)*len) {
        free(bytes);
        return NULL;
    }
    return bytes;
}

static int same(AssetIoBuffer *a, AssetIoBuffer *b) {
    size_t alen = 0, blen = 0;
    const uint8_t *ab = asset_io_buffer_data(a, &alen);
    const uint8_t *bb = asset_io_buffer_data(b, &blen);
    return ab && bb && alen == blen && memcmp(ab, bb, alen) == 0;
}

int main(int argc, char **argv) {
    if (argc < 3 || argc > 4) {
        fprintf(stderr, "usage: %s FILE OUT [FORMAT]\n", argv[0]);
        return 2;
    }
    const char *format = argc == 4 ? argv[3] : NULL;
    Worker w = {.mutex = PTHREAD_MUTEX_INITIALIZER, .changed = PTHREAD_COND_INITIALIZER};
    w.src = open(argv[1], O_RDONLY);
    w.out = open(argv[2], O_RDWR | O_CREAT | O_TRUNC, 0644);
    if (w.src < 0 || w.out < 0) {
        perror("open");
        return 1;
    }
    size_t size = 0;
    uint8_t *source = read_all(w.src, &size);
    if (!source) {
        perror("read");
        return 1;
    }
    w.driver = pthread_self();
    pthread_t thread;
    check(pthread_create(&thread, NULL, worker, &w));

    AssetIoRegistry *registry = asset_io_registry_new(1);
    AssetIoOp *op = asset_io_op_parse(registry, format, size);
    if (!op)
        fail("parse");
    drive(&w, op, "parse");
    AssetIoStructure *structure = asset_io_op_take_structure(op);
    if (!structure)
        fail("parse result");
    asset_io_free(op);

    AssetIoUpdates *updates = asset_io_updates_new();
    if (asset_io_updates_metadata(updates, 1, 1, (const uint8_t *)XMP, strlen(XMP)) != 0)
        fail("set XMP");
    op = asset_io_op_write(structure, updates);
    if (!op)
        fail("write");
    drive(&w, op, "write");
    AssetIoStructure *written = asset_io_op_take_structure(op);
    if (!written)
        fail("write result");
    asset_io_free(op);

    check(pthread_mutex_lock(&w.mutex));
    w.stop = 1;
    check(pthread_cond_broadcast(&w.changed));
    check(pthread_mutex_unlock(&w.mutex));
    check(pthread_join(thread, NULL));

    /* The worker-driven parse matches the blocking parse of the same bytes. */
    AssetIoAsset *blocking = asset_io_parse_memory(registry, format, source, size);
    AssetIoStructure *expected = blocking ? asset_io_asset_structure(blocking) : NULL;
    AssetIoBuffer *a = asset_io_structure_json(structure);
    AssetIoBuffer *b = expected ? asset_io_structure_json(expected) : NULL;
    if (!a || !b || !same(a, b))
        fail("caller-driven parse differs from the blocking parse");

    /* The written file is byte for byte the blocking write, and has the XMP. */
    size_t out_len = 0;
    uint8_t *output = read_all(w.out, &out_len);
    AssetIoBuffer *c = blocking ? asset_io_write_memory(blocking, updates) : NULL;
    size_t c_len = 0;
    const uint8_t *c_bytes = c ? asset_io_buffer_data(c, &c_len) : NULL;
    if (!output || !c_bytes || c_len != out_len || memcmp(c_bytes, output, out_len) != 0)
        fail("the worker-driven write differs from the blocking write");
    AssetIoAsset *reparsed = asset_io_parse_memory(registry, format, output, out_len);
    if (!reparsed)
        fail("parse the output");
    AssetIoBuffer *xmp = asset_io_metadata_bytes(reparsed, 1);
    size_t xmp_len = 0;
    const uint8_t *xmp_bytes = xmp ? asset_io_buffer_data(xmp, &xmp_len) : NULL;
    if (!xmp_bytes || xmp_len != strlen(XMP) || memcmp(xmp_bytes, XMP, xmp_len) != 0)
        fail("XMP missing from the written file");

    printf("%s: %zu reads and writes on a worker thread; output %zu bytes\n", argv[1], w.jobs,
           out_len);

    AssetIoBuffer *buffers[] = {a, b, c, xmp};
    for (size_t i = 0; i < sizeof buffers / sizeof buffers[0]; i++)
        asset_io_free(buffers[i]);
    asset_io_free(reparsed);
    asset_io_free(expected);
    asset_io_free(blocking);
    asset_io_free(written);
    asset_io_free(updates);
    asset_io_free(structure);
    asset_io_free(registry);
    free(output);
    free(source);
    close(w.out);
    close(w.src);
    return 0;
}
