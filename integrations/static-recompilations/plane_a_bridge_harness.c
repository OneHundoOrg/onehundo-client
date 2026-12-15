/**
 * @file plane_a_bridge_harness.c
 * @brief Reference shared-runtime bridge (protocol ADR-007): names the game only by the hash of its
 *        image, asks the daemon which guest ranges the matched pack watches, and publishes just
 *        those ranges each frame, in guest byte order, at the offsets the daemon gave.
 *
 * Usage: plane_a_bridge_harness <socket> <rom_hash_hex>
 * Guest RAM here is a flat 64 KiB at guest address 0x7E0000; frame 4 sets guest byte 0x7E0020 to 1.
 */
#define _POSIX_C_SOURCE 200809L

#include "onehundo/onehundo.h"
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <time.h>

#define GUEST_RAM_BASE 0x7E0000ULL
#define GUEST_RAM_SIZE 0x10000U
#define MAX_RANGES     32U

static uint8_t g_guest_ram[GUEST_RAM_SIZE];

static void sleep_micros(unsigned long us) {
    struct timespec ts;
    ts.tv_sec = (time_t)(us / 1000000UL);
    ts.tv_nsec = (long)((us % 1000000UL) * 1000UL);
    nanosleep(&ts, NULL);
}

int main(int argc, char **argv) {
    onehundo_client_config_t cfg;
    onehundo_context_t *ctx = NULL;
    onehundo_region_descriptor_t region;
    onehundo_requested_region_t ranges[MAX_RANGES];
    onehundo_diagnostics_t diag;
    uint32_t count = 0U;
    uint32_t frame;
    uint32_t published = 0U;
    int tries;

    if (argc < 3) {
        fprintf(stderr, "usage: %s <socket> <rom_hash_hex>\n", argv[0]);
        return 2;
    }
    memset(g_guest_ram, 0, sizeof(g_guest_ram));

    onehundo_client_config_init(&cfg);
    cfg.canonical_game_id = NULL; /* the runtime doesn't know it; the pack is found by rom_hash */
    cfg.rom_hash = argv[2];
    cfg.producer_id = "sample_runtime_bridge";
    cfg.session_id = NULL;
    cfg.ingestion_plane = ONEHUNDO_PLANE_MEMORY_ARENA;
    cfg.ipc_endpoint_path = argv[1];
    if (onehundo_init(&ctx, &cfg, sizeof(cfg)) != ONEHUNDO_OK || !ctx) {
        fprintf(stderr, "[plane_a_bridge_harness] onehundo_init failed\n");
        return 1;
    }

    /* One region at offset 0 maps the arena; the daemon lays the pack's ranges out itself. */
    memset(&region, 0, sizeof(region));
    region.struct_size = sizeof(region);
    region.api_version = ONEHUNDO_API_VERSION;
    region.region_id = 0U;
    region.guest_base_address = GUEST_RAM_BASE;
    region.size_bytes = GUEST_RAM_SIZE;
    region.endianness = ONEHUNDO_ENDIAN_BIG;
    region.coherence = ONEHUNDO_COHERENCE_COHERENT;
    (void)onehundo_arena_register_region(ctx, &region, sizeof(region));

    /* Wait (a real bridge: keep running frames) until HELLO_ACK says what to publish. */
    for (tries = 0; tries < 200 && count == 0U; tries++) {
        (void)onehundo_arena_get_requested_regions(ctx, ranges, sizeof(ranges[0]), MAX_RANGES, &count);
        if (count == 0U) {
            sleep_micros(5000UL);
        }
    }
    if (count > MAX_RANGES) {
        count = MAX_RANGES;
    }

    for (frame = 1U; frame <= 6U; frame++) {
        uint32_t slot_idx = 0U;
        void *buf = NULL;
        size_t cap = 0U;
        uint64_t used = 0U;
        uint32_t r;
        int fits = 1;

        if (frame == 4U) {
            g_guest_ram[0x20] = 1U;
        }
        if (count == 0U) {
            break; /* no pack for this game: publish nothing */
        }
        if (onehundo_arena_acquire_slot(ctx, &slot_idx, &buf, &cap) != ONEHUNDO_OK) {
            (void)onehundo_emit_lifecycle_signal(ctx, ONEHUNDO_SIGNAL_FRAME_GAP, 1U);
            continue;
        }
        for (r = 0U; r < count; r++) {
            uint64_t start = ranges[r].guest_base_address;
            uint64_t end = ranges[r].offset_in_payload + ranges[r].size_bytes;
            if (start < GUEST_RAM_BASE || start - GUEST_RAM_BASE + ranges[r].size_bytes > GUEST_RAM_SIZE ||
                end > (uint64_t)cap) {
                fits = 0; /* outside this guest's memory or the slot: skip the whole frame */
                break;
            }
            memcpy((uint8_t *)buf + ranges[r].offset_in_payload,
                   g_guest_ram + (start - GUEST_RAM_BASE),
                   (size_t)ranges[r].size_bytes);
            if (end > used) {
                used = end;
            }
        }
        {
            onehundo_snapshot_slot_header_t hdr;
            memset(&hdr, 0, sizeof(hdr));
            hdr.struct_size = sizeof(hdr);
            hdr.api_version = ONEHUNDO_API_VERSION;
            hdr.sequence_number = frame;
            hdr.timestamp_nanos = (uint64_t)frame * 16666667ULL;
            hdr.lifecycle_signal = fits ? ONEHUNDO_SIGNAL_NORMAL_FRAME : ONEHUNDO_SIGNAL_FRAME_GAP;
            hdr.frame_gap_count = fits ? 0U : 1U;
            hdr.payload_size_bytes = fits ? used : 0U;
            if (onehundo_arena_publish_slot(ctx, slot_idx, &hdr) == ONEHUNDO_OK && fits) {
                published++;
            }
        }
        sleep_micros(12000UL);
    }

    sleep_micros(30000UL);
    memset(&diag, 0, sizeof(diag));
    diag.struct_size = sizeof(diag);
    (void)onehundo_get_diagnostics(ctx, &diag, sizeof(diag));
    printf("bridge ranges=%u published=%u connected=%u\n", (unsigned)count, (unsigned)published,
           (unsigned)diag.is_connected);
    onehundo_shutdown(ctx);
    return 0;
}
