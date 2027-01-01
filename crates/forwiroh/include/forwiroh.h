#ifndef FORWIROH_H
#define FORWIROH_H
#include <stdint.h>
#include <stddef.h>
#ifdef __cplusplus
extern "C" {
#endif
typedef struct Handle ForwirohHandle;
#define FORWIROH_MAX_PACKET_SIZE 65535
#define FORWIROH_C_ABI_VERSION 1
#define FORWIROH_CONTROL_API_VERSION 1
/* Query {"op":"api_info"} through command for runtime versions and capabilities.
 * Adding C functions is compatible; changing existing signatures requires a new ABI. */
/* Maximum packet length and minimum receive buffer capacity, not the VPN MTU. */
size_t forwiroh_max_packet_size(void);
/* Static version string. Do not free it. */
const char *forwiroh_version(void);
/* Owned JSON strings: release with forwiroh_string_free. */
char *forwiroh_crypto_info(void);
char *forwiroh_qr_code(const char *text);
/* All calls block. Use worker threads, including opening and shutdown.
 * Desktop open persists an owner-only identity in path; only one process can
 * own that state directory. Mobile open uses an external 32-byte Keychain key. */
ForwirohHandle *forwiroh_open_desktop(const char *path, const char *name, char **error);
ForwirohHandle *forwiroh_open(const char *path, const char *name, const uint8_t key[32], char **error);
/* Flags apply for the handle lifetime. Zero preserves the original open behavior.
 * Unknown bits fail. Require hybrid X25519MLKEM768 before peer data exchange,
 * while allowing independent TLS negotiation with relays and lookup services. */
#define FORWIROH_REQUIRE_HYBRID 1u
ForwirohHandle *forwiroh_open_desktop_with_flags(const char *path, const char *name, uint32_t flags, char **error);
ForwirohHandle *forwiroh_open_with_flags(const char *path, const char *name, const uint8_t key[32], uint32_t flags, char **error);
/* Commands return {"data":...} or {"error":"...","error_code":"..."}.
 * Accept missing/unknown codes from older/newer cores; see docs/control-api.md. */
char *forwiroh_command(ForwirohHandle *, const char *json);
char *forwiroh_next_event(ForwirohHandle *);
int32_t forwiroh_send_packet(ForwirohHandle *, const char *session, const uint8_t *, size_t);
int32_t forwiroh_receive_packet(ForwirohHandle *, const char *session, uint8_t *, size_t);
/* Send returns 0/-1. Receive returns length, 0 for closed, or -1 on error.
 * Receive requires FORWIROH_MAX_PACKET_SIZE bytes even if the MTU is smaller.
 * The _ex variants clear *error on success/closed and return owned error JSON
 * on failure. error may be NULL. Release error JSON with string_free.
 * A too-small buffer does not consume a packet. Use one reader per session. */
int32_t forwiroh_send_packet_ex(ForwirohHandle *, const char *session, const uint8_t *, size_t, char **error);
int32_t forwiroh_receive_packet_ex(ForwirohHandle *, const char *session, uint8_t *, size_t, char **error);
void forwiroh_string_free(char *);
/* Shutdown wakes blocked calls. Join ALL callers before free. */
void forwiroh_shutdown(ForwirohHandle *);
void forwiroh_free(ForwirohHandle *);
#ifdef __ANDROID__
/* Call on the current JNI thread before open; arguments are JNIEnv* and jobject.
 * Retains the Application context. Check for a pending JNI exception afterwards. */
void forwiroh_android_init(void *environment, void *application);
#endif
#ifdef __cplusplus
}
#endif
#endif
