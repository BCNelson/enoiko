---
layout: home

hero:
  name: "Enoiko"
  text: "Self-hosted cloud storage"
  tagline: "Your data, inside your walls. Files, calendar & contacts — blazingly fast, written in Rust"
  image:
    src: /logo.svg
    alt: Enoiko Logo
  actions:
    - theme: brand
      text: Get Started
      link: /guide/installation
    - theme: alt
      text: View on GitHub
      link: https://github.com/Enoiko/enoiko
    - theme: alt
      text: Why Enoiko?
      link: /guide/

features:
  - icon: 🚀
    title: Blazingly Fast
    details: Single Rust binary (~26 MB download), <1s cold start, 30–50 MB idle RAM.
  - icon: 📁
    title: Full File Management
    details: Chunked uploads, BLAKE3 deduplication, trash, favourites, full-text search, thumbnails.
  - icon: 🔗
    title: WebDAV / CalDAV / CardDAV
    details: RFC-compliant protocols for files, calendars, and contacts. Works with all major clients.
  - icon: 📝
    title: Office Editing (WOPI)
    details: Edit documents in Collabora Online or OnlyOffice directly in the browser.
  - icon: 🔐
    title: Security First
    details: JWT + DPoP + Opaque (Argon2id), OIDC/SSO (Keycloak, Authentik, Azure AD), role-based access, shared links.
  - icon: 🌍
    title: 14 Languages
    details: EN, ES, DE, FR, IT, PT, NL, ZH, JA, KO, AR, HI, FA, RU — and growing.
---

## Who is this for?

Anyone who would rather host their files, calendars and contacts than rent them: **an individual with a single account, a family, an association, a team, or a company with thousands of users.** Enoiko is designed and measured against deployments of up to roughly **10,000 users** — large enough to run an organisation, small enough that one person can operate it without an SRE team on call.

**Collaboration is the point, not an add-on.** Shared drives, per-resource grants, share links, group membership and live updates are the product; a feature that works only for a single owner isn't finished. If you want a personal backup drive, simpler tools exist.

**Your data stays yours, and stays recoverable.** Standard protocols — WebDAV, CalDAV, CardDAV — so your existing clients work and nothing locks you in. Background consistency checks guard against drift, and backups cover the database and the blob store as one unit, with a restore that verifies before it promotes.

Enoiko is not trying to replicate Nextcloud's plugin ecosystem. It is a smaller stack: one Rust binary and PostgreSQL, starting in under a second, with a NextCloud-compatible API so you can migrate without changing clients.

See [What is Enoiko?](/guide/) for the detail, or [Quick Start](/guide/installation) to run it.
