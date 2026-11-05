# Freehold source store

Private. Holds house branches and `freehold-*` tags, or a mirror of a build dependency.
Build from a tag, not from this branch. See `FREEHOLD-REBRAND.md` Part 6.

This branch is the default so that no automation reads upstream configuration: Dependabot only looks
at the default branch. Do not merge upstream into it, and do not merge automated dependency updates:
lockfile pins are deliberate.
