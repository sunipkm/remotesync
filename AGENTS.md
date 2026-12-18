# Instructions for Coding Agents

This file is intended for coding agents working in this repository.
Follow [CONTRIBUTING.md](CONTRIBUTING.md): its code conventions apply to every code change, and its documentation style applies to every document.

The most frequently violated rules:

- Write documentation in a formal technical register, one sentence per line, with no line starting in lowercase.
- Apply a style correction to the whole document, not only to the sentence that prompted it.
- Verify every claim against the code before writing it, and leave no placeholders.
- Do not use `unwrap`, `expect` or `panic!` outside tests.

Reference documentation is in `docs/`; designs not yet fully implemented are in the development repository's `docs/proposals/remotesync/`.
