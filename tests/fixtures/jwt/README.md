Test-only JWT keys. Never use them outside the test suite.

- `rsa-4096-*`: a 4096-bit RSA key pair (SPKI, PKCS#1 and JWK encodings of the public key).
- `rsa-3072-public.pem`: a 3072-bit public key, used to check that keys under 4096 bits are rejected.
