/* Rust FFI bridge for the vendored PlayFair GPL-3.0 implementation.
 * Copyright (C) 2026 Rust Phone Control contributors.
 */
#include <stdint.h>
#include <string.h>
#include "playfair.h"

int rust_phone_playfair_unwrap(const uint8_t message3[164], const uint8_t wrapped_key[72], uint8_t output[16]) {
    if (message3 == 0 || wrapped_key == 0 || output == 0) return -1;
    union { uint32_t alignment; uint8_t bytes[164]; } message3_copy;
    union { uint32_t alignment; uint8_t bytes[72]; } wrapped_key_copy;
    memcpy(message3_copy.bytes, message3, sizeof(message3_copy.bytes));
    memcpy(wrapped_key_copy.bytes, wrapped_key, sizeof(wrapped_key_copy.bytes));
    playfair_decrypt(message3_copy.bytes, wrapped_key_copy.bytes, output);
    memset(message3_copy.bytes, 0, sizeof(message3_copy.bytes));
    memset(wrapped_key_copy.bytes, 0, sizeof(wrapped_key_copy.bytes));
    return 0;
}