#!/usr/bin/env python3
"""SipHash-1-3 of a Rust `Hash for str`, as binary-install 0.4.1 names its cache directories.

`wasm-pack` (via binary-install) stores a downloaded tool under
`<cache>/<name>-<hex>` where hex is the little-endian hex of SipHasher13::new().finish()
over the URL's Rust Hash (the string bytes plus one 0xff byte). This script reproduces
that exactly, so a pre-seeded cache directory is the one wasm-pack would have created.
Reference vectors (binary-install 0.4.1):
  9411bdb1a3e2bbb9  wasm-bindgen 0.2.129 x86_64-unknown-linux-musl
  1ceaaea8b7b5f7e0  binaryen version_117 x86_64-linux
"""
import sys

MASK = (1 << 64) - 1


def rotl(x, b):
    return ((x << b) | (x >> (64 - b))) & MASK


def sipround(v0, v1, v2, v3):
    v0 = (v0 + v1) & MASK
    v1 = rotl(v1, 13)
    v1 ^= v0
    v0 = rotl(v0, 32)
    v2 = (v2 + v3) & MASK
    v3 = rotl(v3, 16)
    v3 ^= v2
    v0 = (v0 + v3) & MASK
    v3 = rotl(v3, 21)
    v3 ^= v0
    v2 = (v2 + v1) & MASK
    v1 = rotl(v1, 17)
    v1 ^= v2
    v2 = rotl(v2, 32)
    return v0, v1, v2, v3


def siphash13(data, k0=0, k1=0):
    v0 = k0 ^ 0x736F6D6570736575
    v1 = k1 ^ 0x646F72616E646F6D
    v2 = k0 ^ 0x6C7967656E657261
    v3 = k1 ^ 0x7465646279746573
    b = len(data) & 0xFF
    n = len(data) // 8
    for i in range(n):
        m = int.from_bytes(data[i * 8:(i + 1) * 8], "little")
        v3 ^= m
        v0, v1, v2, v3 = sipround(v0, v1, v2, v3)
        v0 ^= m
    tail = data[n * 8:]
    m = (b << 56) | int.from_bytes(tail + b"\x00" * (8 - len(tail)), "little")
    v3 ^= m
    v0, v1, v2, v3 = sipround(v0, v1, v2, v3)
    v0 ^= m
    v2 ^= 0xFF
    for _ in range(3):
        v0, v1, v2, v3 = sipround(v0, v1, v2, v3)
    return v0 ^ v1 ^ v2 ^ v3


def main():
    if len(sys.argv) != 2:
        sys.exit("usage: siphash13.py URL")
    url = sys.argv[1]
    h = siphash13(url.encode() + b"\xff")
    print(h.to_bytes(8, "little").hex())


if __name__ == "__main__":
    main()
