# `rust-s3-navigator` — Foundational Architecture & Specification

> **Status:** Initialized scaffold (extracted from `GEMINI.md` sections 5–7). Architectural decisions, module specs (`specs/*.md`), and implementation details are pending Phase A design confirmation.

## 1. Project Overview

`rust-s3-navigator` is a two-component S3-compatible object storage navigator and media explorer:

1. **Rust Backend:** Exposes full S3-compatible connection parameters to navigate buckets/prefixes/objects, evaluate effective permissions, generate/serve media thumbnails, and stream/process requests for the frontend.
2. **Web UI Frontend:** Provides a responsive, visually polished interface for browsing bucket files and folders, viewing media files in a gallery, loading thumbnails, paginating in the classic Google Picasa style, and playing video files using browser-native capabilities with YouTube-grade optimizations (smart buffering, playback statistics, advanced speed controls, loop controls, and stream selection settings).

---

## 2. Spec-to-Code Map

*(Extracted from `GEMINI.md` Section 5 — to be populated as `specs/*.md` documents are confirmed.)*

| Spec Document | Owned Repository Files |
| :--- | :--- |
| `SPEC.md` | Root architecture, repository topology, non-negotiables, and toolchain conventions |
| `specs/*.md` | *Pending Phase A architectural confirmation* |

---

## 3. Architectural Non-Negotiables

*(Extracted from `GEMINI.md` Section 6 — to be populated upon Phase A architectural confirmation.)*

- *Pending Phase A architectural confirmation.*

---

## 4. Toolchain & Execution Conventions

*(Extracted from `GEMINI.md` Section 7 — to be populated upon Phase A architectural confirmation.)*

- *Pending Phase A architectural confirmation.*
