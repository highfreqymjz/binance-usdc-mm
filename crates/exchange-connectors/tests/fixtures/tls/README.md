Historical test-only certificate provenance. This localhost fixture is **not** production TLS, a deployed trust root, or a Real-Run security check. Its test files should be removed with obsolete loopback infrastructure under [the final design](../../../../../docs/FINAL_SYSTEM_DESIGN.md) §17; do not transfer this certificate into a live deployment.

Self-signed loopback-only test certificate and key for `localhost`.
Used solely by tests/public_stream_loopback.rs; it protects nothing.
