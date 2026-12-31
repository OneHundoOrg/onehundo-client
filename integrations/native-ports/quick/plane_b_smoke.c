/**
 * @file plane_b_smoke.c
 * @brief Generic Plane B smoke emitter: one `UNLOCK_REQUEST` through `onehundo.h`, SPECTATOR only.
 *
 * Shows how onehundod classifies a live Plane B unlock for any pack (TRUSTED or SELF_REPORTED, with
 * provenance) without recording progress: SPECTATOR never mutates progression, so nothing it sends
 * reaches a profile. There is no mode option on purpose. Run it against an isolated daemon: its own
 * HOME (or its save watchers read your real saves), --config-dir without credentials, --data-dir,
 * --socket, --lock-file, --health-addr and an unreachable --platform-url.
 *
 *   plane_b_smoke <canonical_game_id> <producer_id> <achievement_id> [socket]
 *
 * Build (POSIX, from onehundo-client):
 *   gcc -std=c99 -pedantic -Wall -Wextra -Werror -I../onehundo-protocol/include \
 *     -I../onehundo-protocol/reference/c integrations/native-ports/quick/plane_b_smoke.c \
 *     ../onehundo-protocol/reference/c/transport_posix.c -o plane_b_smoke
 * Build (Windows, MSVC):
 *   cl /W4 /WX /I..\onehundo-protocol\include /I..\onehundo-protocol\reference\c \
 *     integrations\native-ports\quick\plane_b_smoke.c \
 *     ..\onehundo-protocol\reference\c\transport_win32.c advapi32.lib
 */
#ifdef _WIN32
#define WIN32_LEAN_AND_MEAN
#include <windows.h>
#else
#define _POSIX_C_SOURCE 200809L
#include <time.h>
#endif

#include "onehundo/onehundo.h"
#include <stdio.h>
#include <string.h>

static void sleep_10ms(void) {
#ifdef _WIN32
    Sleep(10);
#else
    struct timespec wait = {0, 10000000};
    nanosleep(&wait, NULL);
#endif
}

#ifndef _WIN32
static void session_uuid(char out[37]) {
    unsigned char b[16];
    size_t got = 0;
    FILE *f = fopen("/dev/urandom", "rb");
    if (f) {
        got = fread(b, 1, sizeof(b), f);
        fclose(f);
    }
    if (got != sizeof(b)) {
        unsigned long x = (unsigned long)time(NULL);
        size_t i;
        for (i = 0; i < sizeof(b); ++i) {
            x = x * 1103515245UL + 12345UL;
            b[i] = (unsigned char)(x >> 16);
        }
    }
    b[6] = (unsigned char)((b[6] & 0x0fU) | 0x40U);
    b[8] = (unsigned char)((b[8] & 0x3fU) | 0x80U);
    snprintf(out, 37, "%02x%02x%02x%02x-%02x%02x-%02x%02x-%02x%02x-%02x%02x%02x%02x%02x%02x",
             b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
             b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]);
}
#endif

int main(int argc, char **argv) {
    onehundo_client_config_t cfg;
    onehundo_context_t *ctx = NULL;
    onehundo_diagnostics_t diag;
    int tries;
#ifndef _WIN32
    char sid[37];
#endif

    if (argc < 4 || argc > 5) {
        fprintf(stderr, "usage: %s <canonical_game_id> <producer_id> <achievement_id> [socket]\n", argv[0]);
        return 2;
    }
    onehundo_client_config_init(&cfg);
    cfg.canonical_game_id = argv[1];
    cfg.producer_id = argv[2];
#ifdef _WIN32
    /* Let transport_win32.c generate a fresh RFC 4122 UUID v4 via RtlGenRandom. */
    cfg.session_id = NULL;
#else
    session_uuid(sid);
    cfg.session_id = sid;
#endif
    cfg.ingestion_plane = ONEHUNDO_PLANE_SEMANTIC_EVENT;
    cfg.progression_mode = ONEHUNDO_PROGRESSION_MODE_SPECTATOR;
    cfg.trust_tier = ONEHUNDO_TRUST_TIER_VERIFIED_INTEGRATION;
    cfg.ipc_endpoint_path = (argc == 5) ? argv[4] : NULL;

    if (onehundo_init(&ctx, &cfg, sizeof(cfg)) != ONEHUNDO_OK || !ctx) {
        fprintf(stderr, "plane_b_smoke: init failed\n");
        return 1;
    }
    (void)onehundo_unlock_request(ctx, argv[3]);

    memset(&diag, 0, sizeof(diag));
    for (tries = 0; tries < 300; ++tries) {
        memset(&diag, 0, sizeof(diag));
        diag.struct_size = (uint32_t)sizeof(diag);
        if (onehundo_get_diagnostics(ctx, &diag, sizeof(diag)) != ONEHUNDO_OK || !diag.is_connected ||
            (diag.events_emitted > 0 && diag.events_acked >= diag.events_emitted)) {
            break;
        }
        sleep_10ms();
    }
    printf("plane_b_smoke: session=%s mode=SPECTATOR connected=%u emitted=%llu acked=%llu dropped=%llu\n",
#ifdef _WIN32
           "win32-auto",
#else
           sid,
#endif
           (unsigned)diag.is_connected, (unsigned long long)diag.events_emitted,
           (unsigned long long)diag.events_acked, (unsigned long long)diag.events_dropped);
    (void)onehundo_shutdown(ctx);
    return (diag.is_connected && diag.events_acked >= 1) ? 0 : 1;
}
