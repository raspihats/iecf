# Handoff - iecf (2026-12-01)

For whoever continues this repository with the repository and nothing
else. iecf is the IEC 61131-3 compiler Prokop builds with: ST and SFC
checked against Ed.3 and written as portable C, with a symbol table and
explained diagnostics. `README.md` is what it is and can do;
`CONTRIBUTING.md` is how a change is made; the book (`docs/`) is the
reference.

## Getting it, and how work is done here

    git clone https://github.com/raspihats/iecf && cd iecf
    cargo build --release
    rustup target add wasm32-unknown-unknown       # for the browser's checker

It stands alone: nothing else is needed to build or test it. Prokop's
own repositories reach it through their umbrella's `west.yml`, whose
`toolchain` group pins the commit Prokop was last tested with and puts
a checkout in `tools/iecf`.

- **Every change is documented in the commit that makes it**: the book
  page that describes what changed, `README.md` when it changes what
  iecf is or does (CONTRIBUTING.md has where each kind of change goes).
- **Before a commit, what CI runs** (`.github/workflows/ci.yml`):
  `cargo fmt --check`, `tools/check-docs.sh`, `cargo clippy --all-targets
  -- -D warnings`, `cargo test`, the browser module's build, and the
  harness (`harness/README.md`: iecf's C on its programs, beside matiec's
  where matiec compiles them, under several C compilers and standards).
- A fix comes with a test that fails without it.
- Commit and push only when asked. This repository's remote is
  **`origin`** (`raspihats/iecf`); it has no release tags yet.
- `.github/workflows/` is not to be changed without florin saying so.

## Where it stands

`main` is `352910c`, pushed - the commit Prokop's 1.0.3 was checked
with, and the one its umbrella pins. The last work (2026-11-30): a value
its type does not hold is reported without needing a CONFIGURATION and
in each program, and code generation goes on past a program that
failed; mutated programs are answered (no panic) and a large project
takes time in proportion; a declaration missing its `;` does not take
the next one with it; an array variable is at most 2 GiB.

**Two builds, and they must be one.** `cargo build --release` makes the
compiler, `target/release/iecf`; `cargo build -p iecf-wasm --target
wasm32-unknown-unknown --profile wasm` makes the checker Prokop's server
hands to the browser, `target/wasm32-unknown-unknown/wasm/iecf_wasm.wasm`.
Both report `<version>+<commit>` (`iecf --version`, the module's
`iecf_version`; `crates/iecf-driver/build.rs` stamps it), and Prokop's
Workbench refuses a checker of another build than the server's compiler
and says so. Rebuilding one and not the other is the usual way they
differ.

## Open

- **One build for both** (florin's choice, not made): either one build
  command that makes both files from one commit and puts `iecf.wasm`
  beside `iecf` (the server already looks there), or the checker
  embedded in the compiler binary and handed out by it (`iecf
  checker-wasm`, say) - one file, so the two cannot differ; about 1.9 MB
  more, and the WebAssembly target needed for every build. Recommended:
  the second.
- **Ed.4** (2025): its additions are not in yet (`docs/compliance.md`).
- **What the C generator does not compile yet** is diagnostic E0009
  (`docs/errors/E0009.md`).
- **A typed intermediate form** between the checker and the C
  generator, raised in a review as a large refactor; not started, and
  not to be started without a reason a test can show.
