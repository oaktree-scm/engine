<img src="https://raw.githubusercontent.com/oaktree-scm/.github/main/headers/engine.svg">

# engine

Works things out from what is stored. [Oak](https://github.com/oaktree-scm) is a source control server: source code, reviews, issues, pipelines and releases in one program.

| Crate | What is in it |
|---|---|
| `oaktree-derive` | Trees, history, blame, copies and code search |
| `oaktree-merge` | Three-way merge, replay, landing and bisect |
| `oaktree-mount` | Virtual checkouts through FUSE: a file is loaded when it is first read |

Nothing here is the only copy of anything. It can all be worked out again from [storage](https://github.com/oaktree-scm/storage).

## Work on it

```sh
cargo clippy --workspace --all-targets -- -D warnings
cargo nextest run --workspace
```

The tests use [cargo-nextest](https://nexte.st). The mount tests need FUSE. The source has no `unsafe` code and no comments; [guard](https://github.com/oaktree-scm/guard) makes the build refuse both.

Oak is version 0.1 and has not been used in production. No license has been chosen yet, so the usual copyright rules apply. Found a security problem? [Report it privately](https://github.com/oaktree-scm/.github/blob/main/SECURITY.md).
