# Security Policy

## Supported versions

Security fixes are accepted against the latest `main` branch and tagged releases (`0.1.x`) of this repository.

## Reporting a vulnerability

Please **do not** open a public GitHub issue for security-sensitive reports.

Prefer one of the following:

1. **GitHub Security Advisories** — use [Report a vulnerability](https://github.com/unified-field-dev/pion/security/advisories/new) on this repository when available.
2. Contact the maintainers privately via the repository owner listed at https://github.com/unified-field-dev/pion.

Include:

- a description of the issue and its impact
- steps to reproduce or a proof of concept when possible
- affected crate names and versions

We will acknowledge receipt as soon as practical and coordinate a fix and disclosure timeline with you.

## Client certificates on the agent routes

Pion does not terminate TLS. Set `PION_REQUIRE_CLIENT_CERT=1` when the agent routes sit behind a proxy that enforces mutual TLS (for example HAProxy's `:8443` frontend with `verify required`). Pion then rejects any `/api/parton/*` request whose `x-ssl-client-verify` header is not `0`.

The header is only as trustworthy as the proxy. Have the mTLS frontend set it from `ssl_c_verify`, and delete any client-supplied copy on every other frontend. Without that, a caller on a public listener can send `x-ssl-client-verify: 0` themselves. Keep the flag off until the proxy does this.

`POST /api/parton/enroll/sign-csr` is the one agent route the flag does not cover. A new agent calls it before it has a certificate, trading its one-time enrollment token and a CSR for a 24 h client certificate signed by the deployment's control-plane mTLS CA. The token goes through the same checks as a first heartbeat (pending, unexpired, matching hash, source IP when `PARTON_ENROLLMENT_VERIFY_SOURCE_IP` is on), and the issued certificate carries only the CSR's common name with client-auth usage. The proxy has to reach this route without `verify required`. The CA key stays sealed in Neutrino and is unsealed for each signature. Until the ticket is claimed by the agent's first heartbeat, the same token can be used to sign more than one CSR.

## Scope

In scope: vulnerabilities in this repository's crates, documentation that could cause unsafe production defaults, and CI/supply-chain issues in this repository.

Out of scope: vulnerabilities solely in third-party databases or HTTP reverse proxies unless Pion mishandles them in a security-relevant way.
