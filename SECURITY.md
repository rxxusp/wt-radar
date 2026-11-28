# Security Policy

## Supported Versions

| Version | Security Updates |
| :--- | :--- |
| `1.0.x` | Supported |
| `< 1.0.0` | Unsupported |

## Reporting a Vulnerability

**Please do not report security vulnerabilities via public GitHub issues or pull requests.**

Report vulnerabilities privately through one of the following channels:

1. **GitHub Security Advisories (preferred)**: Open a private draft advisory via **Security → Advisories → Report a vulnerability** on the `wt-radar/wt-radar` repository.
2. **Encrypted Email**: Contact `security@wt-radar.dev` with a clear description, reproduction steps, affected crate/version, and impact assessment.

### Response SLA

- **Acknowledgment**: Within 48 hours of receipt.
- **Triage & Severity Classification**: Within 5 business days (CVSS v3.1).
- **Fix & Coordinated Disclosure**: Critical and high-severity issues are prioritized for immediate patch releases with CVE assignment and credit (unless anonymity is requested).

## Security & Privacy Guarantees

`wt-radar` is engineered around strict privacy and supply-chain boundaries:

- **Zero-Code Wire Protocol**: `wt-radar-hub` receives only salted BLAKE3 digests (`repo_hash`, `path_hash`, `branch_hash`, `symbol_hash`, `signature_hash`), numeric line ranges, and lease TTL metadata. Plaintext fields are stripped by `wt-radar-proto` before serialization.
- **Local Socket Hardening**: The Unix domain socket (`$XDG_RUNTIME_DIR/wt-radar.sock` or `$TMPDIR/wt-radar-<user>.sock`) is created with `0600` permissions so only the local user can query or subscribe to daemon events.
- **Transport & Identity Security**: `wt-radar-hub` supports mutual TLS (`--auth-mode mtls`) and OIDC/JWT validation (`--auth-mode oidc`) with JWKS rotation.
- **Minimal Attack Surface**: Production OCI images (`ghcr.io/wt-radar/wt-radar-hub` and `ghcr.io/wt-radar/wt-radar`) are built on `gcr.io/distroless/cc-debian12:nonroot` (UID `65532`) with no shell or package manager.
- **Verifiable Releases**: All official releases ship with SHA-256 checksums, Cosign keyless Sigstore signatures, SLSA Level 3 build provenance attestations, and CycloneDX 1.5 SBOMs.

### Verifying Release Artifacts

```bash
# Verify container image signature with Cosign
cosign verify ghcr.io/wt-radar/wt-radar-hub:1.0.0 \
  --certificate-identity-regexp="^https://github.com/wt-radar/wt-radar/\.github/workflows/release\.yml@" \
  --certificate-oidc-issuer="https://token.actions.githubusercontent.com"

# Verify GitHub release provenance attestation
gh attestation verify wt-radar-cli-aarch64-apple-darwin.tar.xz --repo wt-radar/wt-radar
```

For a detailed cryptographic threat model, see [`docs/privacy-and-security.md`](docs/privacy-and-security.md).
