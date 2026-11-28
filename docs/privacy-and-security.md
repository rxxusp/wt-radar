# Privacy, Cryptography & Security Model

`wt-radar` is built for security-conscious engineering teams, regulated enterprises, and AI-assisted monorepos where source code, internal file paths, branch names, and symbol identifiers are confidential intellectual property.

---

## 1. Zero-Code Privacy-by-Architecture

When operating locally (`hub.enabled = false`), **zero network traffic leaves your machine**.

When team synchronization is enabled (`hub.enabled = true`), `wt-radar` enforces a strict **Zero-Code Wire Invariant**: the coordination hub (`wt-radar-hub`) never sees raw source code, diffs, plaintext file paths, branch names, or symbol names.

### Salted BLAKE3 Key Derivation & Domain Separation

Implemented in `crates/wt-radar-proto/src/domain.rs` (`SaltedHasher`):

1. **Key Derivation**: A 256-bit key is derived locally from your organization/project salt (`WT_RADAR_SALT`, configurable via `hub.salt_env_var`) using BLAKE3's built-in KDF:
   ```text
   key = blake3::derive_key("wt-radar v1 salted-hash key derivation", salt_bytes)
   ```
2. **Domain-Separated Keyed Hashing**: Every identifier category is hashed using `blake3::Hasher::new_keyed(&key)` with a null-byte domain separator so identical strings in different contexts never produce colliding digests:
   - `repo_hash` = `BLAKE3_keyed(key, "repo\0" || normalized_repo_id)`
   - `path_hash` = `BLAKE3_keyed(key, "path\0" || posix_normalized_rel_path)`
   - `branch_hash` = `BLAKE3_keyed(key, "branch\0" || trimmed_branch)`
   - `symbol_hash` = `BLAKE3_keyed(key, "symbol\0" || rel_path || "\0" || symbol_kind || "\0" || qualified_name)`
   - `signature_hash` = `BLAKE3_keyed(key, "signature\0" || whitespace_collapsed_signature)`
3. **Type-Boundary Stripping**: The `From<DomainType> for pb::WireType` conversions in `wt-radar-proto` physically discard all plaintext fields (`local_path`, `local_branch`, `local_root`, `local_name`) before protobuf serialization. Even a bug in downstream telemetry or hub storage cannot leak plaintext paths onto the wire.

### What Travels Over the Wire vs. What Stays Local

| Field | Transmitted to `wt-radar-hub`? | Notes |
| :--- | :---: | :--- |
| Source code contents / diff text | **Never** | Evaluated purely locally via `gix` + Tree-sitter |
| Plaintext file paths / branch names / symbol names | **Never** | Stripped at `wt-radar-proto` protobuf conversion |
| Organization salt (`WT_RADAR_SALT`) | **Never** | Distributed out-of-band (Vault, 1Password, SSO secrets) |
| Salted BLAKE3 hashes (`repo_hash`, `path_hash`, `symbol_hash`, `signature_hash`) | Yes | 64-char hex digests; opaque without `WT_RADAR_SALT` |
| Numeric `LineRange` (`start_line`, `end_line`) | Yes | Required for cross-workstation Tier 2 overlap checks |
| Critical asset boolean & `critical_rule_id` | Yes | Rule IDs (e.g., `builtin:migration:dir`) without file contents |
| Developer/Agent ID & lease TTL metadata | Yes | Opaque identity (`dev_id` / OIDC `sub`, optional `agent_id`, `60s` TTL) |

### Threat Model & Salt Hygiene

| Threat | Mitigation |
| :--- | :--- |
| **Compromised hub database or Redis/Valkey cache** | Only salted BLAKE3 digests and ephemeral 60s leases exist in hub memory/storage. Without `WT_RADAR_SALT`, an attacker cannot run dictionary attacks against common filenames (`src/auth.rs`, `Cargo.lock`). |
| **Compromised TLS proxy or webhook channel** | Hub webhooks (Slack/Discord/Mattermost) emit hashed identifiers and rule metadata unless resolved locally; end-to-end mTLS prevents proxy snooping. |
| **Salt compromise** | Rotate `WT_RADAR_SALT` across the team; all active ephemeral leases expire automatically within `60s` (`lease_ttl_secs`) and re-register under the new key. Generate salts with `openssl rand -hex 32` (256 bits of entropy). |
| **Local multi-user workstation snooping** | Local Unix domain socket is bound inside `$XDG_RUNTIME_DIR` or `$TMPDIR` with `0600` file permissions (owner read/write only). |
| **Ghost state after laptop loss or crash** | Ephemeral leases expire after `60s` without a valid `Heartbeat` and are purged by the hub reaper. |

---

## 2. Transport & Identity Authentication

`wt-radar-hub` supports three authentication modes via `--auth-mode` (`WT_RADAR_HUB_AUTH_MODE`):

### Mutual TLS (`--auth-mode mtls`)

Authenticates both server and client certificates at the TLS handshake layer via `tonic::transport::ServerTlsConfig`.

**Hub configuration:**
```bash
wt-radar-hub \
  --grpc-addr 0.0.0.0:50051 \
  --auth-mode mtls \
  --tls-cert /etc/wt-radar/certs/server.crt \
  --tls-key /etc/wt-radar/certs/server.key \
  --tls-client-ca /etc/wt-radar/certs/ca.crt
```

**Client `.wtradar.toml` configuration:**
```toml
[hub]
enabled = true
endpoint = "https://wt-radar-hub.internal:50051"

[hub.auth]
ca_cert_path = "/etc/wt-radar/certs/ca.crt"
client_cert_path = "~/.config/wt-radar/client.crt"
client_key_path = "~/.config/wt-radar/client.key"
```

### OIDC / JWT Bearer Authentication (`--auth-mode oidc`)

Validates `Authorization: Bearer <jwt>` metadata on every gRPC RPC (`StreamSync`, `Heartbeat`, `GetClusterState`) against your identity provider's JWKS endpoint (Okta, Auth0, Keycloak, Entra ID, Google Workspace, Dex), enforcing `iss`, `aud`, and `exp` claims.

**Hub configuration:**
```bash
wt-radar-hub \
  --grpc-addr 0.0.0.0:50051 \
  --auth-mode oidc \
  --oidc-issuer "https://idp.example.internal/realms/engineering" \
  --oidc-audience "wt-radar-hub" \
  --oidc-jwks-url "https://idp.example.internal/realms/engineering/protocol/openid-connect/certs"
```

**Client `.wtradar.toml` configuration:**
```toml
[hub]
enabled = true
endpoint = "https://wt-radar-hub.internal:50051"

[hub.auth]
oidc_issuer_url = "https://idp.example.internal/realms/engineering"
oidc_audience = "wt-radar-hub"
oidc_token_env_var = "WT_RADAR_OIDC_TOKEN"
```

> **Note**: For local development or air-gapped integration tests without a live JWKS server, `--oidc-hs256-secret` is supported on `wt-radar-hub`. Use asymmetric RS256/ES256 JWKS or mTLS in production.

---

## 3. Air-Gapped & Regulated Deployments

`wt-radar` has zero telemetry, zero phone-home endpoints, and zero required internet access at runtime:

- **Distroless nonroot images**: Both `ghcr.io/wt-radar/wt-radar-hub` and `ghcr.io/wt-radar/wt-radar` run on `gcr.io/distroless/cc-debian12:nonroot` (UID `65532`) with `readOnlyRootFilesystem: true` and all Linux capabilities dropped.
- **Air-gapped Helm profile**: Use [`deploy/helm/wt-radar-hub/values-airgapped.yaml`](../deploy/helm/wt-radar-hub/values-airgapped.yaml) to pin images by SHA-256 digest from an internal OCI registry, mount internal PKI certificates, and enforce a Kubernetes `NetworkPolicy` blocking all external egress traffic.
- **Supply-chain verification**: Mirror images only after verifying Cosign Sigstore signatures, SLSA Level 3 provenance attestations, and CycloneDX 1.5 SBOMs (see [`SECURITY.md`](../SECURITY.md)).
