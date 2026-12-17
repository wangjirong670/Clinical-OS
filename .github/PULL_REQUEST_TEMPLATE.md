## Summary

<!-- Concisely describe what changed and why. -->

## Architectural Alignment
- [ ] Preserves the three invariants in `INVARIANTS.md` (`BranchHandle` vs `MainGate`, deterministic three-light gate without fail-open, human Confirm · Record)
- [ ] Keeps the core runtime thin and UI-agnostic (no static workflow locks or specialty hardcoding in the kernel)
- [ ] No real patient PHI/PII, copyrighted textbooks, `.env` files, or secrets included
- [ ] `cargo test --locked` passes locally
- [ ] I have read [`CONTRIBUTING.md`](CONTRIBUTING.md) and agree to its AGPL-3.0 / dual-licensing contributor terms
